//! Local minicom-style serial/UART monitor engine (runs on the laptop).

use std::collections::{BTreeSet, VecDeque};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::db::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortInfo {
    pub path: PathBuf,
    pub label: String,
}

pub fn discover_ports() -> Vec<PortInfo> {
    let mut found: BTreeSet<(PathBuf, String)> = BTreeSet::new();
    if let Ok(entries) = fs::read_dir("/dev/serial/by-id") {
        for entry in entries.flatten() {
            let path = entry.path();
            let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            let label = entry.file_name().to_string_lossy().to_string();
            found.insert((canonical, label));
        }
    }
    for prefix in ["ttyUSB", "ttyACM"] {
        if let Ok(entries) = fs::read_dir("/dev") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with(prefix) {
                    let path = entry.path();
                    let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                    found.insert((canonical, path.to_string_lossy().to_string()));
                }
            }
        }
    }
    found
        .into_iter()
        .map(|(path, label)| PortInfo { path, label })
        .collect()
}

#[derive(Default)]
struct LockState {
    held: BTreeSet<PathBuf>,
}

static LOCKS: OnceLock<Mutex<LockState>> = OnceLock::new();

pub struct PortGuard {
    path: PathBuf,
}

impl Drop for PortGuard {
    fn drop(&mut self) {
        if let Some(locks) = LOCKS.get() {
            if let Ok(mut state) = locks.lock() {
                state.held.remove(&self.path);
            }
        }
    }
}

pub fn acquire_port(path: &Path) -> Result<PortGuard> {
    let normalized = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let locks = LOCKS.get_or_init(|| Mutex::new(LockState::default()));
    let mut state = locks
        .lock()
        .map_err(|_| Error::Invalid("serial port lock poisoned".into()))?;
    if state.held.contains(&normalized) {
        return Err(Error::Conflict {
            state: "busy".into(),
            message: format!("serial port {} is busy", normalized.display()),
        });
    }
    state.held.insert(normalized.clone());
    Ok(PortGuard { path: normalized })
}

pub fn port_is_busy(path: &Path) -> bool {
    let normalized = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    LOCKS
        .get()
        .and_then(|locks| locks.lock().ok())
        .is_some_and(|state| state.held.contains(&normalized))
}

fn open_serial_fd(path: &Path, baud: u32) -> Result<File> {
    let cpath = CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| Error::Invalid("serial path contains NUL".into()))?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        let hint = if err.kind() == std::io::ErrorKind::PermissionDenied {
            "; add your user to the dialout (or uucp) group and log in again"
        } else {
            ""
        };
        return Err(Error::Invalid(format!(
            "open serial {}: {err}{hint}",
            path.display()
        )));
    }
    let file = unsafe { File::from_raw_fd(fd) };
    configure_termios(file.as_raw_fd(), baud)?;
    Ok(file)
}

fn speed_constant(baud: u32) -> Option<libc::speed_t> {
    Some(match baud {
        9600 => libc::B9600,
        57600 => libc::B57600,
        115200 => libc::B115200,
        230400 => libc::B230400,
        460800 => libc::B460800,
        921600 => libc::B921600,
        _ => return None,
    })
}

fn configure_termios(fd: RawFd, baud: u32) -> Result<()> {
    if let Some(speed) = speed_constant(baud) {
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut tio) != 0 {
                return Err(Error::Io(std::io::Error::last_os_error()));
            }
            libc::cfmakeraw(&mut tio);
            tio.c_cflag &= !(libc::CSTOPB | libc::PARENB | libc::CRTSCTS);
            tio.c_cflag |= libc::CLOCAL | libc::CREAD | libc::CS8;
            tio.c_cc[libc::VMIN] = 0;
            tio.c_cc[libc::VTIME] = 0;
            tio.c_cflag &= !libc::CBAUD;
            tio.c_cflag |= speed;
            tio.c_ispeed = speed;
            tio.c_ospeed = speed;
            if libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0 {
                return Err(Error::Io(std::io::Error::last_os_error()));
            }
        }
        return Ok(());
    }
    if baud != 74880 {
        return Err(Error::Invalid(format!(
            "unsupported serial baud {baud}; use 9600, 57600, 74880, 115200, 460800, or 921600"
        )));
    }
    // ESP8266 boot logs use 74880 baud, which needs Linux termios2/BOTHER.
    unsafe {
        let mut tio: libc::termios2 = std::mem::zeroed();
        if libc::ioctl(fd, libc::TCGETS2, &mut tio) != 0 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        tio.c_iflag &= !(libc::IGNBRK
            | libc::BRKINT
            | libc::PARMRK
            | libc::ISTRIP
            | libc::INLCR
            | libc::IGNCR
            | libc::ICRNL
            | libc::IXON);
        tio.c_oflag &= !libc::OPOST;
        tio.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG | libc::IEXTEN);
        tio.c_cflag &= !(libc::CSIZE | libc::PARENB | libc::CBAUD | libc::CSTOPB | libc::CRTSCTS);
        tio.c_cflag |= libc::CS8 | libc::CLOCAL | libc::CREAD | libc::BOTHER;
        tio.c_ispeed = baud;
        tio.c_ospeed = baud;
        tio.c_cc[libc::VMIN] = 0;
        tio.c_cc[libc::VTIME] = 0;
        if libc::ioctl(fd, libc::TCSETS2, &tio) != 0 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

pub struct SerialSession {
    pub path: PathBuf,
    pub baud: u32,
    writer: File,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    rx: Receiver<Vec<u8>>,
    _guard: PortGuard,
}

impl SerialSession {
    pub fn open(path: &Path, baud: u32) -> Result<Self> {
        let guard = acquire_port(path)?;
        let file = open_serial_fd(path, baud)?;
        let mut reader_file = file.try_clone()?;
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let reader = thread::Builder::new()
            .name("keel-serial".into())
            .spawn(move || {
                let mut buf = [0u8; 512];
                while !stop_flag.load(Ordering::Relaxed) {
                    match reader_file.read(&mut buf) {
                        Ok(0) => thread::sleep(Duration::from_millis(10)),
                        Ok(n) => {
                            if tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            })
            .map_err(|err| Error::Io(std::io::Error::other(err.to_string())))?;
        Ok(Self {
            path: path.to_path_buf(),
            baud,
            writer: file,
            stop,
            reader: Some(reader),
            rx,
            _guard: guard,
        })
    }

    pub fn drain(&self) -> Vec<u8> {
        let mut out = Vec::new();
        while let Ok(chunk) = self.rx.try_recv() {
            out.extend_from_slice(&chunk);
        }
        out
    }

    pub fn write_raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer
            .write_all(bytes)
            .and_then(|_| self.writer.flush())
            .map_err(Error::Io)
    }

    pub fn send_line(&mut self, text: &str, eol: LineEnding) -> Result<()> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.extend_from_slice(eol.bytes());
        self.write_raw(&bytes)
    }

    fn modem_bits(&self) -> Result<i32> {
        let mut bits: i32 = 0;
        let rc = unsafe { libc::ioctl(self.writer.as_raw_fd(), libc::TIOCMGET, &mut bits) };
        if rc != 0 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        Ok(bits)
    }

    fn set_modem_bits(&self, bits: i32) -> Result<()> {
        let rc = unsafe { libc::ioctl(self.writer.as_raw_fd(), libc::TIOCMSET, &bits) };
        if rc != 0 {
            return Err(Error::Io(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    pub fn set_dtr(&self, high: bool) -> Result<()> {
        let mut bits = self.modem_bits()?;
        if high {
            bits |= libc::TIOCM_DTR;
        } else {
            bits &= !libc::TIOCM_DTR;
        }
        self.set_modem_bits(bits)
    }

    pub fn set_rts(&self, high: bool) -> Result<()> {
        let mut bits = self.modem_bits()?;
        if high {
            bits |= libc::TIOCM_RTS;
        } else {
            bits &= !libc::TIOCM_RTS;
        }
        self.set_modem_bits(bits)
    }

    pub fn pulse_reset(&self) -> Result<()> {
        let mut bits = self.modem_bits()?;
        bits &= !libc::TIOCM_RTS;
        self.set_modem_bits(bits)?;
        thread::sleep(Duration::from_millis(50));
        let mut bits = self.modem_bits()?;
        bits |= libc::TIOCM_RTS;
        self.set_modem_bits(bits)
    }
}

impl Drop for SerialSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    Cr,
    CrLf,
}

impl LineEnding {
    pub fn bytes(self) -> &'static [u8] {
        match self {
            LineEnding::Lf => b"\n",
            LineEnding::Cr => b"\r",
            LineEnding::CrLf => b"\r\n",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LineEnding::Lf => "LF",
            LineEnding::Cr => "CR",
            LineEnding::CrLf => "CRLF",
        }
    }

    pub fn next(self) -> Self {
        match self {
            LineEnding::Lf => LineEnding::Cr,
            LineEnding::Cr => LineEnding::CrLf,
            LineEnding::CrLf => LineEnding::Lf,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Text,
    Raw,
    Hex,
}

impl ViewMode {
    pub fn label(self) -> &'static str {
        match self {
            ViewMode::Text => "TEXT",
            ViewMode::Raw => "RAW",
            ViewMode::Hex => "HEX",
        }
    }

    pub fn next(self) -> Self {
        match self {
            ViewMode::Text => ViewMode::Raw,
            ViewMode::Raw => ViewMode::Hex,
            ViewMode::Hex => ViewMode::Text,
        }
    }
}

struct BufferChunk {
    at: SystemTime,
    bytes: Vec<u8>,
}

pub struct SerialBuffer {
    chunks: VecDeque<BufferChunk>,
    len: usize,
    max_bytes: usize,
}

pub fn format_timestamp(at: SystemTime) -> String {
    let duration = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = duration.as_secs() as libc::time_t;
    let millis = duration.subsec_millis();
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&secs, &mut tm);
    }
    format!("{:02}:{:02}:{:02}.{:03}", tm.tm_hour, tm.tm_min, tm.tm_sec, millis)
}

impl SerialBuffer {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            len: 0,
            max_bytes: max_bytes.max(1),
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        self.push_at(data, SystemTime::now());
    }

    pub fn push_at(&mut self, data: &[u8], at: SystemTime) {
        if data.is_empty() {
            return;
        }
        self.chunks.push_back(BufferChunk {
            at,
            bytes: data.to_vec(),
        });
        self.len += data.len();
        while self.len > self.max_bytes {
            let excess = self.len - self.max_bytes;
            let front_len = self.chunks.front().map(|c| c.bytes.len()).unwrap_or(0);
            if front_len <= excess {
                self.chunks.pop_front();
                self.len -= front_len;
            } else {
                if let Some(front) = self.chunks.front_mut() {
                    front.bytes.drain(..excess);
                }
                self.len -= excess;
            }
        }
    }

    pub fn clear(&mut self) {
        self.chunks.clear();
        self.len = 0;
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len);
        for chunk in &self.chunks {
            out.extend_from_slice(&chunk.bytes);
        }
        out
    }

    fn chunk_ends(&self) -> Vec<(usize, SystemTime)> {
        let mut end = 0;
        let mut out = Vec::with_capacity(self.chunks.len());
        for chunk in &self.chunks {
            end += chunk.bytes.len();
            out.push((end, chunk.at));
        }
        out
    }

    fn timestamp_at(ends: &[(usize, SystemTime)], offset: usize) -> SystemTime {
        let index = ends.partition_point(|(end, _)| *end <= offset);
        ends.get(index).map(|(_, at)| *at).unwrap_or(UNIX_EPOCH)
    }

    fn text_of(bytes: &[u8]) -> String {
        let mut out = String::new();
        for ch in String::from_utf8_lossy(bytes).chars() {
            match ch {
                '\n' => out.push('\n'),
                '\r' => {}
                '\t' => out.push('\t'),
                c if c.is_control() => out.push('.'),
                c => out.push(c),
            }
        }
        out
    }

    fn text_raw(&self, raw: bool, timestamps: bool) -> String {
        let bytes = self.bytes();
        let ends = self.chunk_ends();
        let total = bytes.len();
        let mut out = String::new();
        let mut offset = 0usize;
        let mut first = true;
        for segment in bytes.split(|byte| *byte == b'\n') {
            if !first {
                out.push('\n');
            }
            first = false;
            let trailing_empty = offset == total && segment.is_empty();
            if timestamps && !trailing_empty {
                out.push('[');
                out.push_str(&format_timestamp(Self::timestamp_at(&ends, offset)));
                out.push_str("] ");
            }
            if raw {
                out.push_str(&String::from_utf8_lossy(segment));
            } else {
                out.push_str(&Self::text_of(segment));
            }
            offset += segment.len() + 1;
        }
        out
    }

    pub fn text(&self) -> String {
        self.text_raw(false, false)
    }

    pub fn hex(&self) -> String {
        self.hex_stamped(false)
    }

    fn hex_stamped(&self, timestamps: bool) -> String {
        let bytes = self.bytes();
        let ends = self.chunk_ends();
        let mut out = String::new();
        for (offset, chunk) in bytes.chunks(16).enumerate() {
            if timestamps {
                out.push('[');
                out.push_str(&format_timestamp(Self::timestamp_at(&ends, offset * 16)));
                out.push_str("] ");
            }
            out.push_str(&format!("{:08x}  ", offset * 16));
            for index in 0..16 {
                if let Some(byte) = chunk.get(index) {
                    out.push_str(&format!("{byte:02x} "));
                } else {
                    out.push_str("   ");
                }
            }
            out.push(' ');
            for byte in chunk {
                let ch = if byte.is_ascii_graphic() || *byte == b' ' {
                    *byte as char
                } else {
                    '.'
                };
                out.push(ch);
            }
            out.push('\n');
        }
        out
    }

    pub fn render(&self, mode: ViewMode) -> String {
        match mode {
            ViewMode::Text => self.text(),
            ViewMode::Raw => self.text_raw(true, false),
            ViewMode::Hex => self.hex(),
        }
    }

    pub fn render_with_timestamps(&self, mode: ViewMode, timestamps: bool) -> String {
        match mode {
            ViewMode::Text => self.text_raw(false, timestamps),
            ViewMode::Raw => self.text_raw(true, timestamps),
            ViewMode::Hex => self.hex_stamped(timestamps),
        }
    }

    pub fn filtered(&self, query: &str, mode: ViewMode) -> String {
        self.filtered_with(query, mode, false)
    }

    pub fn filtered_with(&self, query: &str, mode: ViewMode, timestamps: bool) -> String {
        let rendered = self.render_with_timestamps(mode, timestamps);
        if query.is_empty() {
            return rendered;
        }
        let needle = query.to_lowercase();
        rendered
            .lines()
            .filter(|line| line.to_lowercase().contains(&needle))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub fn max_buf_default() -> usize {
    256 * 1024
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_bounds_evicts_oldest_and_renders_hex_text() {
        let mut buffer = SerialBuffer::new(5);
        buffer.push(b"abc");
        buffer.push(b"defg");
        assert_eq!(buffer.len(), 5);
        assert_eq!(buffer.bytes(), b"cdefg");
        let text = buffer.text();
        assert!(text.contains("cdefg"));
        let hex = buffer.hex();
        assert!(hex.contains("00000000"));
        assert!(hex.contains("63 64 65 66 67"));
        buffer.clear();
        assert_eq!(buffer.len(), 0);
    }

    #[test]
    fn port_lock_is_exclusive_and_releases_on_drop() {
        let path = PathBuf::from("/tmp/keel-serial-test-nonexistent");
        let guard = acquire_port(&path).unwrap();
        assert!(port_is_busy(&path));
        assert!(acquire_port(&path).is_err());
        drop(guard);
        assert!(!port_is_busy(&path));
    }

    #[test]
    fn eol_and_modes_cycle() {
        assert_eq!(LineEnding::Lf.bytes(), b"\n");
        assert_eq!(LineEnding::Cr.bytes(), b"\r");
        assert_eq!(LineEnding::CrLf.bytes(), b"\r\n");
        assert_eq!(LineEnding::Lf.next(), LineEnding::Cr);
        assert_eq!(LineEnding::Cr.next(), LineEnding::CrLf);
        assert_eq!(ViewMode::Text.next(), ViewMode::Raw);
        assert_eq!(ViewMode::Raw.next(), ViewMode::Hex);
    }

    #[test]
    fn timestamps_format_and_apply_per_line() {
        assert_eq!(format_timestamp(UNIX_EPOCH).len(), 12);
        let stamp = format_timestamp(UNIX_EPOCH + Duration::from_millis(3_723_456));
        assert!(stamp.ends_with(".456"), "stamp {stamp}");
        let mut buffer = SerialBuffer::new(1024);
        buffer.push_at(b"first\n", UNIX_EPOCH + Duration::from_millis(3_723_456));
        buffer.push_at(b"second\n", UNIX_EPOCH + Duration::from_millis(3_724_500));
        let stamped = buffer.render_with_timestamps(ViewMode::Text, true);
        let lines: Vec<_> = stamped.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with('['));
        assert!(lines[0][13..].starts_with("] "));
        assert!(lines[0].ends_with("first"));
        assert!(lines[1].ends_with("second"));
        assert_ne!(lines[0][..13].to_string(), lines[1][..13].to_string());
        let plain = buffer.render_with_timestamps(ViewMode::Text, false);
        assert_eq!(plain, "first\nsecond\n");
        let raw = buffer.render_with_timestamps(ViewMode::Raw, true);
        assert!(raw.starts_with('['));
        let hex = buffer.render_with_timestamps(ViewMode::Hex, true);
        assert!(hex.starts_with('['));
    }

    #[test]
    fn filter_matches_case_insensitively() {
        let mut buffer = SerialBuffer::new(1024);
        buffer.push(b"boot ok\nwifi failed\nready\n");
        let filtered = buffer.filtered("WIFI", ViewMode::Text);
        assert_eq!(filtered, "wifi failed");
    }

    #[test]
    fn pty_round_trip_and_modem_control_when_available() {
        unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK);
            if master < 0 {
                return;
            }
            if libc::grantpt(master) != 0 || libc::unlockpt(master) != 0 {
                libc::close(master);
                return;
            }
            let name = libc::ptsname(master);
            if name.is_null() {
                libc::close(master);
                return;
            }
            let slave = std::ffi::CStr::from_ptr(name).to_string_lossy().to_string();
            let mut session = SerialSession::open(Path::new(&slave), 115200).unwrap();
            session.write_raw(b"ping").unwrap();
            let mut master_file = File::from_raw_fd(master);
            let mut got = Vec::new();
            for _ in 0..50 {
                let mut buf = [0u8; 64];
                if let Ok(n) = master_file.read(&mut buf) {
                    if n > 0 {
                        got.extend_from_slice(&buf[..n]);
                        if got.windows(4).any(|w| w == b"ping") {
                            break;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            assert!(got.windows(4).any(|w| w == b"ping"), "got {got:?}");
            got.clear();
            session.send_line("at", LineEnding::CrLf).unwrap();
            for _ in 0..50 {
                let mut buf = [0u8; 64];
                if let Ok(n) = master_file.read(&mut buf) {
                    if n > 0 {
                        got.extend_from_slice(&buf[..n]);
                        if got.windows(4).any(|w| w == b"at\r\n") {
                            break;
                        }
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            assert!(got.windows(4).any(|w| w == b"at\r\n"), "got {got:?}");
            master_file.write_all(b"pong").unwrap();
            let mut received = Vec::new();
            for _ in 0..50 {
                received.extend(session.drain());
                if received.windows(4).any(|w| w == b"pong") {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            assert!(received.windows(4).any(|w| w == b"pong"), "got {received:?}");
        }
    }
}
