//! Modbus RTU port actor.
//!
//! One actor task per physical serial port owns the `SerialStream` and
//! serializes all Modbus requests through an mpsc channel. Each request
//! carries its own unit id, so multiple devices on one RS485 bus multiplex
//! correctly through a single actor.
//!
//! Framing for FC 0x03/0x04/0x06 is handled directly rather than via
//! `tokio-modbus` because LuxPower/EG4 firmware sends 7-byte exception frames
//! (`[unit, fc|0x80, addr_hi, addr_lo, exc_code, crc_lo, crc_hi]`) instead of
//! the standard 5-byte frame; standard decoders reject the CRC and stall until
//! timeout.

use anyhow::Result;
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const FC_READ_HOLDING: u8 = 0x03;
const FC_READ_INPUT: u8 = 0x04;
const FC_WRITE_SINGLE: u8 = 0x06;

#[derive(Clone)]
pub struct PortHandle {
    tx: tokio::sync::mpsc::Sender<PortRequest>,
}

enum PortRequest {
    ReadInput {
        unit_id: u8,
        addr: u16,
        qty: u16,
        resp: tokio::sync::oneshot::Sender<anyhow::Result<Vec<u16>>>,
    },
    ReadHolding {
        unit_id: u8,
        addr: u16,
        qty: u16,
        resp: tokio::sync::oneshot::Sender<anyhow::Result<Vec<u16>>>,
    },
    WriteSingleRegister {
        unit_id: u8,
        addr: u16,
        value: u16,
        resp: tokio::sync::oneshot::Sender<anyhow::Result<()>>,
    },
}

impl PortHandle {
    pub async fn read_input_registers(&self, unit_id: u8, addr: u16, qty: u16) -> Result<Vec<u16>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(PortRequest::ReadInput {
                unit_id,
                addr,
                qty,
                resp: tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("port actor unavailable"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("port actor dropped"))?
    }

    pub async fn read_holding_registers(
        &self,
        unit_id: u8,
        addr: u16,
        qty: u16,
    ) -> Result<Vec<u16>> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(PortRequest::ReadHolding {
                unit_id,
                addr,
                qty,
                resp: tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("port actor unavailable"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("port actor dropped"))?
    }

    pub async fn write_single_register(&self, unit_id: u8, addr: u16, value: u16) -> Result<()> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.tx
            .send(PortRequest::WriteSingleRegister {
                unit_id,
                addr,
                value,
                resp: tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("port actor unavailable"))?;
        rx.await
            .map_err(|_| anyhow::anyhow!("port actor dropped"))?
    }
}

struct PortEntry {
    handle: Arc<PortHandle>,
    baud: u32,
}

static PORT_ACTORS: Lazy<Mutex<HashMap<String, PortEntry>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// Get the actor for a physical port, spawning one if needed. Actors are
/// keyed by port spec (device path or `usb-serial:<SN>`, see
/// [`super::ports`]); a port has exactly one actor at one baud rate, and
/// requesting a different baud for an already-open port is a configuration
/// conflict that fails loudly.
pub async fn get_or_spawn_port_actor(
    path: &str,
    baud: u32,
    timeout_secs: u64,
) -> Result<Arc<PortHandle>> {
    {
        let actors = PORT_ACTORS.lock().unwrap();
        if let Some(entry) = actors.get(path) {
            if entry.baud != baud {
                return Err(anyhow::anyhow!(
                    "port {} already open at {} baud, requested {}",
                    path,
                    entry.baud,
                    baud
                ));
            }
            return Ok(entry.handle.clone());
        }
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<PortRequest>(32);
    let handle = Arc::new(PortHandle { tx });
    PORT_ACTORS.lock().unwrap().insert(
        path.to_string(),
        PortEntry {
            handle: handle.clone(),
            baud,
        },
    );
    let path_s = path.to_string();
    tokio::spawn(async move {
        run_port_actor(path_s.clone(), baud, timeout_secs, rx).await;
        let _ = PORT_ACTORS.lock().unwrap().remove(&path_s);
    });
    Ok(handle)
}

/// Minimum quiet time between transactions on the bus. The inverter MCU
/// services the dongle UART at low priority; firing the next request the
/// instant the previous response is parsed makes it occasionally drop one.
const INTER_REQUEST_GAP: tokio::time::Duration = tokio::time::Duration::from_millis(50);

fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in data {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

fn check_crc(frame: &[u8]) -> bool {
    if frame.len() < 3 {
        return false;
    }
    let (payload, crc_bytes) = frame.split_at(frame.len() - 2);
    crc16(payload).to_le_bytes() == crc_bytes
}

fn encode_request(unit_id: u8, fc: u8, addr: u16, arg: u16) -> [u8; 8] {
    let mut buf = [0u8; 8];
    buf[0] = unit_id;
    buf[1] = fc;
    buf[2..4].copy_from_slice(&addr.to_be_bytes());
    buf[4..6].copy_from_slice(&arg.to_be_bytes());
    let crc = crc16(&buf[..6]);
    buf[6..8].copy_from_slice(&crc.to_le_bytes());
    buf
}

fn format_exception(code: u8, reg: Option<u16>) -> String {
    let desc = match code {
        0x01 => "illegal function",
        0x02 => "illegal data address",
        0x03 => "illegal data value",
        0x04 => "device failure",
        0x06 => "device busy",
        _ => "unknown exception",
    };
    match reg {
        Some(r) => format!("Modbus exception 0x{code:02X} ({desc}) on register {r}"),
        None => format!("Modbus exception 0x{code:02X} ({desc})"),
    }
}

#[derive(Debug)]
enum WireError {
    /// Device answered with a valid Modbus exception frame (bus is healthy).
    Exception(String),
    /// Transport, CRC, or framing error (port should be dropped and reopened).
    Transport(anyhow::Error),
}

async fn read_exception<S: AsyncRead + Unpin>(io: &mut S, hdr: [u8; 2]) -> WireError {
    let mut exc = [0u8; 7];
    exc[0] = hdr[0];
    exc[1] = hdr[1];
    if let Err(e) = io.read_exact(&mut exc[2..5]).await {
        return WireError::Transport(e.into());
    }
    if check_crc(&exc[..5]) {
        return WireError::Exception(format_exception(exc[2], None));
    }
    // LuxPower/EG4 firmware includes the 2-byte register address before the
    // exception code: [unit, fc|0x80, addr_hi, addr_lo, exc_code, crc_lo, crc_hi].
    if let Err(e) = io.read_exact(&mut exc[5..7]).await {
        return WireError::Transport(e.into());
    }
    if check_crc(&exc[..7]) {
        let reg = u16::from_be_bytes([exc[2], exc[3]]);
        return WireError::Exception(format_exception(exc[4], Some(reg)));
    }
    WireError::Transport(anyhow::anyhow!("invalid CRC on exception frame"))
}

async fn rtu_read_registers<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    unit_id: u8,
    fc: u8,
    addr: u16,
    qty: u16,
) -> std::result::Result<Vec<u16>, WireError> {
    if qty == 0 || qty > 125 {
        return Err(WireError::Exception(format!(
            "invalid register quantity {qty}"
        )));
    }
    let req = encode_request(unit_id, fc, addr, qty);
    io.write_all(&req)
        .await
        .map_err(|e| WireError::Transport(e.into()))?;
    io.flush()
        .await
        .map_err(|e| WireError::Transport(e.into()))?;

    let mut hdr = [0u8; 2];
    io.read_exact(&mut hdr)
        .await
        .map_err(|e| WireError::Transport(e.into()))?;
    if hdr[0] != unit_id {
        return Err(WireError::Transport(anyhow::anyhow!(
            "unexpected slave address 0x{:02X} (expected 0x{:02X})",
            hdr[0],
            unit_id
        )));
    }
    if hdr[1] == (fc | 0x80) {
        return Err(read_exception(io, hdr).await);
    }
    if hdr[1] != fc {
        return Err(WireError::Transport(anyhow::anyhow!(
            "unexpected function code 0x{:02X} (expected 0x{:02X})",
            hdr[1],
            fc
        )));
    }

    let mut count = [0u8; 1];
    io.read_exact(&mut count)
        .await
        .map_err(|e| WireError::Transport(e.into()))?;
    let expected_bytes = usize::from(qty) * 2;
    if usize::from(count[0]) != expected_bytes {
        return Err(WireError::Transport(anyhow::anyhow!(
            "unexpected byte count {} (expected {})",
            count[0],
            expected_bytes
        )));
    }

    let mut frame = vec![0u8; 3 + expected_bytes + 2];
    frame[0] = hdr[0];
    frame[1] = hdr[1];
    frame[2] = count[0];
    io.read_exact(&mut frame[3..])
        .await
        .map_err(|e| WireError::Transport(e.into()))?;
    if !check_crc(&frame) {
        return Err(WireError::Transport(anyhow::anyhow!(
            "invalid CRC on read response"
        )));
    }

    let regs = frame[3..3 + expected_bytes]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_be_bytes(c))
        .collect();
    Ok(regs)
}

async fn rtu_write_single<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    unit_id: u8,
    addr: u16,
    value: u16,
) -> std::result::Result<(), WireError> {
    let req = encode_request(unit_id, FC_WRITE_SINGLE, addr, value);
    io.write_all(&req)
        .await
        .map_err(|e| WireError::Transport(e.into()))?;
    io.flush()
        .await
        .map_err(|e| WireError::Transport(e.into()))?;

    let mut hdr = [0u8; 2];
    io.read_exact(&mut hdr)
        .await
        .map_err(|e| WireError::Transport(e.into()))?;
    if hdr[0] != unit_id {
        return Err(WireError::Transport(anyhow::anyhow!(
            "unexpected slave address 0x{:02X} (expected 0x{:02X})",
            hdr[0],
            unit_id
        )));
    }
    if hdr[1] == (FC_WRITE_SINGLE | 0x80) {
        return Err(read_exception(io, hdr).await);
    }
    if hdr[1] != FC_WRITE_SINGLE {
        return Err(WireError::Transport(anyhow::anyhow!(
            "unexpected function code 0x{:02X} (expected 0x{:02X})",
            hdr[1],
            FC_WRITE_SINGLE
        )));
    }

    let mut frame = [0u8; 8];
    frame[0] = hdr[0];
    frame[1] = hdr[1];
    io.read_exact(&mut frame[2..])
        .await
        .map_err(|e| WireError::Transport(e.into()))?;
    if !check_crc(&frame) {
        return Err(WireError::Transport(anyhow::anyhow!(
            "invalid CRC on write response"
        )));
    }
    if frame[2..6] != req[2..6] {
        return Err(WireError::Transport(anyhow::anyhow!(
            "write echo mismatch (expected reg {} = {}, got reg {} = {})",
            addr,
            value,
            u16::from_be_bytes([frame[2], frame[3]]),
            u16::from_be_bytes([frame[4], frame[5]]),
        )));
    }
    Ok(())
}

/// The serial port plus the reliability policy around it: lazy open with
/// spec re-resolution, an enforced inter-request gap, one retry on timeout,
/// and drop-to-flush on both transport errors and timeouts. Dropping after a
/// timeout matters for correctness, not just recovery: a late response has
/// no address field and would otherwise be consumed as the answer to the
/// *next* request, silently misattributing register data.
type BoxedCall<'a, T> =
    std::pin::Pin<Box<dyn Future<Output = std::result::Result<T, WireError>> + Send + 'a>>;

struct PortIo {
    spec: String,
    baud: u32,
    timeout_secs: u64,
    port: Option<tokio_serial::SerialStream>,
    last_io: tokio::time::Instant,
}

impl PortIo {
    fn new(spec: String, baud: u32, timeout_secs: u64) -> Self {
        Self {
            spec,
            baud,
            timeout_secs,
            port: None,
            last_io: tokio::time::Instant::now() - INTER_REQUEST_GAP,
        }
    }

    // Re-resolve the spec on every open: a `usb-serial:<SN>` spec finds the
    // adapter's current device node even after a replug renumbered it.
    fn open(&self) -> anyhow::Result<tokio_serial::SerialStream> {
        use tokio_serial::{DataBits, Parity, SerialStream, StopBits};
        let path = super::ports::resolve_port_spec(&self.spec)?;
        let builder = tokio_serial::new(&path, self.baud)
            .data_bits(DataBits::Eight)
            .parity(Parity::None)
            .stop_bits(StopBits::One)
            .timeout(std::time::Duration::from_secs(self.timeout_secs));
        let port = SerialStream::open(&builder)?;
        tracing::info!(
            "opened serial port {path} ({}) at {} baud",
            self.spec,
            self.baud
        );
        Ok(port)
    }

    async fn transact<T>(
        &mut self,
        // A plain `AsyncFnMut` bound trips "implementation is not general
        // enough" here because the actor future must be Send; box explicitly.
        mut call: impl for<'a> FnMut(&'a mut tokio_serial::SerialStream) -> BoxedCall<'a, T>,
    ) -> anyhow::Result<T> {
        let mut retried = false;
        loop {
            // Wait out the quiet gap BEFORE (re)opening so any late or
            // in-flight bytes from a dropped transaction are not captured in
            // the fresh fd's RX buffer.
            tokio::time::sleep_until(self.last_io + INTER_REQUEST_GAP).await;
            let port = match &mut self.port {
                Some(p) => p,
                None => {
                    let p = self
                        .open()
                        .map_err(|e| anyhow::anyhow!("failed to open {}: {e}", self.spec))?;
                    self.port.insert(p)
                }
            };
            let _ = tokio_serial::SerialPort::clear(port, tokio_serial::ClearBuffer::Input);
            let out = tokio::time::timeout(
                tokio::time::Duration::from_secs(self.timeout_secs),
                call(port),
            )
            .await;
            self.last_io = tokio::time::Instant::now();
            match out {
                Ok(Ok(val)) => return Ok(val),
                // Modbus-level exceptions mean the device answered cleanly;
                // keep the port open and do not retry.
                Ok(Err(WireError::Exception(msg))) => return Err(anyhow::anyhow!(msg)),
                Ok(Err(WireError::Transport(e))) => {
                    tracing::warn!(
                        "serial port {} transport error ({e}); reopening on next request",
                        self.spec
                    );
                    self.port = None;
                    return Err(e);
                }
                Err(_) => {
                    // Drop the port to flush the response if it arrives late.
                    self.port = None;
                    if retried {
                        return Err(anyhow::anyhow!("timeout"));
                    }
                    retried = true;
                    tracing::debug!("request on {} timed out; retrying once", self.spec);
                }
            }
        }
    }
}

async fn run_port_actor(
    path: String,
    baud: u32,
    timeout_secs: u64,
    mut rx: tokio::sync::mpsc::Receiver<PortRequest>,
) {
    let mut io = PortIo::new(path, baud, timeout_secs);

    while let Some(msg) = rx.recv().await {
        match msg {
            PortRequest::ReadInput {
                unit_id,
                addr,
                qty,
                resp,
            } => {
                let res = io
                    .transact(|port| {
                        Box::pin(rtu_read_registers(port, unit_id, FC_READ_INPUT, addr, qty))
                    })
                    .await;
                let _ = resp.send(res);
            }
            PortRequest::ReadHolding {
                unit_id,
                addr,
                qty,
                resp,
            } => {
                let res = io
                    .transact(|port| {
                        Box::pin(rtu_read_registers(
                            port,
                            unit_id,
                            FC_READ_HOLDING,
                            addr,
                            qty,
                        ))
                    })
                    .await;
                let _ = resp.send(res);
            }
            PortRequest::WriteSingleRegister {
                unit_id,
                addr,
                value,
                resp,
            } => {
                // Retrying a timed-out write is safe: writing the same value
                // to the same register is idempotent.
                let res = io
                    .transact(|port| Box::pin(rtu_write_single(port, unit_id, addr, value)))
                    .await;
                let _ = resp.send(res);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn baud_mismatch_is_rejected() {
        let path = "/dev/ttyNONEXISTENT-test";
        let first = get_or_spawn_port_actor(path, 19200, 1).await;
        assert!(first.is_ok());
        let err = match get_or_spawn_port_actor(path, 9600, 1).await {
            Ok(_) => panic!("different baud on same port must fail"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("already open at 19200"));
        // Same baud reuses the existing actor
        assert!(get_or_spawn_port_actor(path, 19200, 1).await.is_ok());
    }

    #[tokio::test]
    async fn write_single_decodes_normal_and_luxpower_7_byte_exception() {
        // Real 6000XP capture: write(161, 100) echo
        let (mut client, mut slave) = tokio::io::duplex(64);
        let server = tokio::spawn(async move {
            let mut req = [0u8; 8];
            slave.read_exact(&mut req).await.unwrap();
            assert_eq!(req, [0x01, 0x06, 0x00, 0xA1, 0x00, 0x64, 0xD9, 0xC3]);
            slave.write_all(&req).await.unwrap();
        });
        assert!(rtu_write_single(&mut client, 1, 161, 100).await.is_ok());
        server.await.unwrap();

        // Real 6000XP capture: write(67, 0) -> 7-byte LuxPower exception 0x02
        let (mut client, mut slave) = tokio::io::duplex(64);
        let server = tokio::spawn(async move {
            let mut req = [0u8; 8];
            slave.read_exact(&mut req).await.unwrap();
            assert_eq!(req, [0x01, 0x06, 0x00, 0x43, 0x00, 0x00, 0x78, 0x1E]);
            slave
                .write_all(&[0x01, 0x86, 0x00, 0x43, 0x02, 0x80, 0x79])
                .await
                .unwrap();
        });
        match rtu_write_single(&mut client, 1, 67, 0).await {
            Err(WireError::Exception(msg)) => {
                assert!(msg.contains("0x02"), "got {msg}");
                assert!(msg.contains("illegal data address"), "got {msg}");
                assert!(msg.contains("register 67"), "got {msg}");
            }
            other => panic!("expected Exception, got {other:?}"),
        }
        server.await.unwrap();

        // Standard 5-byte Modbus RTU exception
        let (mut client, mut slave) = tokio::io::duplex(64);
        let server = tokio::spawn(async move {
            let mut req = [0u8; 8];
            slave.read_exact(&mut req).await.unwrap();
            let mut resp = [0x01, 0x86, 0x03, 0x00, 0x00];
            let crc = crc16(&resp[..3]).to_le_bytes();
            resp[3] = crc[0];
            resp[4] = crc[1];
            slave.write_all(&resp).await.unwrap();
        });
        match rtu_write_single(&mut client, 1, 161, 999).await {
            Err(WireError::Exception(msg)) => {
                assert!(msg.contains("0x03"), "got {msg}");
                assert!(msg.contains("illegal data value"), "got {msg}");
            }
            _ => panic!("expected 5-byte Exception"),
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn read_registers_decodes_values_and_rejects_bad_crc() {
        let (mut client, mut slave) = tokio::io::duplex(64);
        let server = tokio::spawn(async move {
            let mut req = [0u8; 8];
            slave.read_exact(&mut req).await.unwrap();
            let mut resp = vec![0x01, 0x03, 0x04, 0x00, 0x14, 0x00, 0x64];
            resp.extend_from_slice(&crc16(&resp).to_le_bytes());
            slave.write_all(&resp).await.unwrap();
        });
        let regs = rtu_read_registers(&mut client, 1, FC_READ_HOLDING, 160, 2)
            .await
            .unwrap();
        assert_eq!(regs, vec![20, 100]);
        server.await.unwrap();

        // Corrupted CRC must surface as Transport error (so port drops/reopens)
        let (mut client, mut slave) = tokio::io::duplex(64);
        let server = tokio::spawn(async move {
            let mut req = [0u8; 8];
            slave.read_exact(&mut req).await.unwrap();
            slave
                .write_all(&[0x01, 0x03, 0x02, 0x00, 0x64, 0x00, 0x00])
                .await
                .unwrap();
        });
        assert!(matches!(
            rtu_read_registers(&mut client, 1, FC_READ_HOLDING, 161, 1).await,
            Err(WireError::Transport(_))
        ));
        server.await.unwrap();
    }
}
