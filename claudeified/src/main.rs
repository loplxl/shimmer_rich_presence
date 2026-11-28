#![cfg_attr(windows, windows_subsystem = "windows")]

use std::{
	env,
	fs,
	io::{self, Read, Write},
	path::PathBuf,
	process,
	thread,
	time::Duration,
};

const APPID: &str = "1576022009857581127";
const INVITE_URL: &str = "https://discord.gg/Tgc4Ka4FQ7";

// While Discord is not running we have to poll for its pipe. The delay starts at MIN and
// doubles up to MAX (2, 4, 8, 15, 15, ...), and goes back to MIN after a successful session.
// While connected there is no polling at all, the thread sleeps inside a blocking read.
const RETRY_MIN_SECS: u64 = 2;
const RETRY_MAX_SECS: u64 = 15;

// Used when config.json (or any of its parent directories) does not exist. These are the raw,
// still JSON-escaped string bodies, exactly as they would appear inside config.json.
const DEFAULT_DETAILS: &[u8] = b"Open source custom OS";
const DEFAULT_STATE: &[u8] = b"Performance, privacy, stability, all in one";
const DEFAULT_BUTTON: &[u8] = b"\\ud83d\\udc51 Join Shimmer OS \\ud83d\\udc51";

// Discord IPC opcodes
const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

const HEADER: usize = 8;
// Incoming payloads (READY, command replies, PING) are tiny. Larger ones are read and dropped.
const PAYLOAD_MAX: usize = 256;
const FRAME_BUF: usize = HEADER + PAYLOAD_MAX;

const PID_DIGITS: usize = 10;

// The SET_ACTIVITY frame is these pieces with state, details, button and the pid in between.
const ACT_PID: &[u8] = b"{\"cmd\":\"SET_ACTIVITY\",\"args\":{\"pid\":";
const ACT_STATE: &[u8] = b",\"activity\":{\"state\":\"";
const ACT_DETAILS: &[u8] = b"\",\"details\":\"";
const ACT_BUTTON: &[u8] = b"\",\"buttons\":[{\"label\":\"";
const ACT_URL: &[u8] = b"\",\"url\":\"";
// Discord only needs a nonce to be a string, and we send one SET_ACTIVITY per connection.
const ACT_END: &[u8] = b"\"}]}},\"nonce\":\"1\"}";

#[cfg(unix)]
type Conn = std::os::unix::net::UnixStream;
#[cfg(windows)]
type Conn = std::fs::File;

// Windows only: empties the working set before we block, so the idle process holds
// (and Task Manager reports) as little resident memory as possible. Pages that are needed
// again are faulted back in on the next wake-up.
#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
	fn SetProcessWorkingSetSize(process: isize, min: usize, max: usize) -> i32;
	fn SetProcessInformation(process: isize, class: i32, info: *const u32, size: u32) -> i32;
}

#[cfg(windows)]
fn trim_memory() {
	// -1 is the "current process" pseudo handle, and (SIZE_T)-1 for both sizes means "trim to zero".
	let _ = unsafe { SetProcessWorkingSetSize(-1, usize::MAX, usize::MAX) };
}

// Windows only, once at start-up. Both calls are best effort: on a Windows that doesn't know the
// setting they fail and nothing changes.
#[cfg(windows)]
fn tune_process() {
	const PROCESS_MEMORY_PRIORITY: i32 = 0;
	const PROCESS_POWER_THROTTLING: i32 = 4;

	// Lowest memory priority: the pages we give up in `trim_memory` are the first ones the
	// system reuses, instead of sitting on the standby list and displacing useful cache.
	let _ = unsafe { SetProcessInformation(-1, PROCESS_MEMORY_PRIORITY, [1u32].as_ptr(), 4) };

	// "Efficiency mode" (EcoQoS): version 1, control mask and state mask both EXECUTION_SPEED.
	// Our brief wake-ups run on efficiency cores / lower clocks.
	let _ = unsafe { SetProcessInformation(-1, PROCESS_POWER_THROTTLING, [1u32, 1, 1].as_ptr(), 12) };
}

#[cfg(not(windows))]
fn tune_process() {}

// Linux with glibc: hands every free heap page (the start-up allocations) back to the kernel.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
unsafe extern "C" {
	fn malloc_trim(pad: usize) -> i32;
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_memory() {
	let _ = unsafe { malloc_trim(0) };
}

#[cfg(not(any(windows, all(target_os = "linux", target_env = "gnu"))))]
fn trim_memory() {}

fn idle(secs: u64) {
	trim_memory();
	thread::sleep(Duration::from_secs(secs));
}

fn main() {
	tune_process();

	// The SET_ACTIVITY frame is built exactly once. The handshake frame is a constant.
	let Some(activity) = load_activity() else { process::exit(1) };

	let mut target = find_target();
	let mut buf = [0u8; FRAME_BUF];
	let mut delay = RETRY_MIN_SECS;

	loop {
		if let Some(mut conn) = open_pipe(&mut target) {
			if exchange(&mut conn, &HELLO, &mut buf).is_ok()
				&& exchange(&mut conn, &activity, &mut buf).is_ok()
			{
				delay = RETRY_MIN_SECS;

				// The activity lives exactly as long as this connection, so there is nothing
				// left to do but wait. The kernel wakes us when Discord closes its end,
				// whether it quit, crashed or was killed. Zero wake-ups until then.
				trim_memory();
				while next_frame(&mut conn, &mut buf).is_ok() {}
			}
			// `conn` is dropped here, which closes the pipe/socket.
		}

		// Discord is not running (or just closed): look for it again shortly.
		idle(delay);
		delay = (delay * 2).min(RETRY_MAX_SECS);
	}
}

// ---------------------------------------------------------------- Discord IPC

// Unix: the socket path is assembled in this stack buffer, so a retry allocates nothing.
// The directory part is looked up once. Socket paths are limited to ~104-108 bytes by the OS,
// so a longer directory could never be connected to anyway.
#[cfg(unix)]
const BASE_MAX: usize = 80;
#[cfg(unix)]
const SUB_MAX: usize = 28;
#[cfg(unix)]
const PATH_BUF: usize = BASE_MAX + SUB_MAX + 12 + 1;

// Native client, then the Flatpak and Snap sandbox locations.
#[cfg(unix)]
const SUBS: [&[u8]; 3] = [b"/", b"/app/com.discordapp.Discord/", b"/snap.discord/"];
#[cfg(unix)]
const _: () = assert!(SUBS[1].len() <= SUB_MAX && SUBS[2].len() <= SUB_MAX);

#[cfg(unix)]
struct Target {
	buf: [u8; PATH_BUF],
	base: usize,
}

#[cfg(windows)]
type Target = ();

#[cfg(unix)]
fn find_target() -> Target {
	use std::os::unix::ffi::OsStrExt;

	let var = ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"]
		.into_iter()
		.find_map(|key| env::var_os(key));

	let mut base: &[u8] = match &var {
		Some(dir) => dir.as_bytes(),
		None => b"/tmp",
	};
	if base.len() > BASE_MAX {
		base = b"/tmp";
	}

	let mut target = Target { buf: [0; PATH_BUF], base: base.len() };
	target.buf[..base.len()].copy_from_slice(base);
	target
}

#[cfg(unix)]
fn open_pipe(target: &mut Target) -> Option<Conn> {
	use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::Path};

	for sub in SUBS {
		let mut at = target.base;
		target.buf[at..at + sub.len()].copy_from_slice(sub);
		at += sub.len();
		target.buf[at..at + 12].copy_from_slice(b"discord-ipc-");
		at += 12;

		// Only the last character changes between the ten candidates.
		for digit in b'0'..=b'9' {
			target.buf[at] = digit;
			let path = Path::new(OsStr::from_bytes(&target.buf[..at + 1]));

			if let Ok(stream) = Conn::connect(path) {
				return Some(stream);
			}
		}
	}

	None
}

#[cfg(windows)]
fn find_target() -> Target {}

#[cfg(windows)]
fn open_pipe(_: &mut Target) -> Option<Conn> {
	let mut path = String::from(r"\\.\pipe\discord-ipc-0");

	for digit in b'0'..=b'9' {
		path.pop();
		path.push(digit as char);

		if let Ok(file) = std::fs::OpenOptions::new().read(true).write(true).open(&path) {
			return Some(file);
		}
	}

	None
}

/// Fills in a frame header (opcode + payload length, both little endian u32).
fn seal(buf: &mut [u8], opcode: u32) {
	let len = (buf.len() - HEADER) as u32;
	buf[..4].copy_from_slice(&opcode.to_le_bytes());
	buf[4..8].copy_from_slice(&len.to_le_bytes());
}

/// Reads one frame into `buf` (header first, payload from `HEADER` on) and returns
/// `(opcode, payload_len)`. A payload longer than `PAYLOAD_MAX` is consumed but only
/// its first `PAYLOAD_MAX` bytes are kept.
fn read_frame<R: Read>(r: &mut R, buf: &mut [u8; FRAME_BUF]) -> io::Result<(u32, usize)> {
	r.read_exact(&mut buf[..HEADER])?;

	let opcode = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
	let len = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;

	let keep = len.min(PAYLOAD_MAX);
	r.read_exact(&mut buf[HEADER..HEADER + keep])?;

	let mut left = len - keep;
	while left > 0 {
		let n = left.min(PAYLOAD_MAX);
		r.read_exact(&mut buf[HEADER..HEADER + n])?;
		left -= n;
	}

	Ok((opcode, len))
}

/// Blocks until the next frame that needs no further handling arrives.
/// PINGs are answered on the spot by echoing their payload back as a PONG, and CLOSE is
/// reported as an error. We keep one connection open for hours, so this matters.
fn next_frame(conn: &mut Conn, buf: &mut [u8; FRAME_BUF]) -> io::Result<()> {
	loop {
		let (opcode, len) = read_frame(conn, buf)?;

		match opcode {
			OP_CLOSE => return Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
			OP_PING => {
				if len <= PAYLOAD_MAX {
					let frame = &mut buf[..HEADER + len];
					seal(frame, OP_PONG);
					conn.write_all(frame)?;
				}
			}
			_ => return Ok(()),
		}
	}
}

/// Sends a prepared frame and consumes Discord's reply.
fn exchange(conn: &mut Conn, frame: &[u8], buf: &mut [u8; FRAME_BUF]) -> io::Result<()> {
	conn.write_all(frame)?;
	next_frame(conn, buf)
}

// The handshake frame never changes, so it is assembled at compile time and lives in
// read-only data: no heap allocation and no code that builds it at runtime.
const HELLO_HEAD: &[u8] = b"{\"v\":1,\"client_id\":\"";
const HELLO_TAIL: &[u8] = b"\"}";
const HELLO_LEN: usize = HEADER + HELLO_HEAD.len() + APPID.len() + HELLO_TAIL.len();

static HELLO: [u8; HELLO_LEN] = build_hello();

const fn build_hello() -> [u8; HELLO_LEN] {
	let mut out = [0u8; HELLO_LEN];

	let op = OP_HANDSHAKE.to_le_bytes();
	let len = ((HELLO_LEN - HEADER) as u32).to_le_bytes();
	let mut i = 0;
	while i < 4 {
		out[i] = op[i];
		out[4 + i] = len[i];
		i += 1;
	}

	let mut at = HEADER;
	at = put(&mut out, at, HELLO_HEAD);
	at = put(&mut out, at, APPID.as_bytes());
	put(&mut out, at, HELLO_TAIL);

	out
}

const fn put(out: &mut [u8; HELLO_LEN], mut at: usize, src: &[u8]) -> usize {
	let mut i = 0;
	while i < src.len() {
		out[at] = src[i];
		at += 1;
		i += 1;
	}
	at
}

/// Builds the SET_ACTIVITY frame.
/// `state`, `details` and `button` are the raw (still JSON-escaped) string bodies
/// from config.json, which were validated by `string()`, so they are copied verbatim.
fn build_activity(state: &[u8], details: &[u8], button: &[u8]) -> Vec<u8> {
	let mut pid = [0u8; PID_DIGITS];

	let parts: [&[u8]; 11] = [
		ACT_PID,
		digits(process::id(), &mut pid),
		ACT_STATE,
		state,
		ACT_DETAILS,
		details,
		ACT_BUTTON,
		button,
		ACT_URL,
		INVITE_URL.as_bytes(),
		ACT_END,
	];

	// Exact capacity: one allocation, no growth, nothing to shrink afterwards, and no limit
	// on the config size (escaped characters take 6 or 12 bytes each).
	let mut b = Vec::with_capacity(HEADER + parts.iter().map(|p| p.len()).sum::<usize>());
	b.extend_from_slice(&[0u8; HEADER]);
	for part in parts {
		b.extend_from_slice(part);
	}
	seal(&mut b, OP_FRAME);
	b
}

/// Decimal digits of `n`, written at the end of `tmp`; returns the used part.
fn digits(mut n: u32, tmp: &mut [u8; PID_DIGITS]) -> &[u8] {
	let mut i = tmp.len();

	loop {
		i -= 1;
		tmp[i] = b'0' + (n % 10) as u8;
		n /= 10;
		if n == 0 {
			break;
		}
	}

	&tmp[i..]
}

// --------------------------------------------------------------------- Config

fn config_file_path() -> Option<PathBuf> {
	let mut path = data_local_dir()?;
	path.push("shimmer_rich_presence");
	path.push("config.json");
	Some(path)
}

#[cfg(windows)]
fn data_local_dir() -> Option<PathBuf> {
	env::var_os("LOCALAPPDATA").map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn data_local_dir() -> Option<PathBuf> {
	env::var_os("HOME").map(|home| PathBuf::from(home).join("Library/Application Support"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn data_local_dir() -> Option<PathBuf> {
	if let Some(dir) = env::var_os("XDG_DATA_HOME") {
		let dir = PathBuf::from(dir);
		if dir.is_absolute() {
			return Some(dir);
		}
	}

	env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
}

/// Reads config.json and builds the SET_ACTIVITY frame.
/// If the file can't be read (it, or a parent directory, doesn't exist) the built-in default is
/// used. Returns None only if the file exists but is invalid (the caller exits quietly).
/// The file's text is freed again before this returns.
fn load_activity() -> Option<Vec<u8>> {
	let Some(text) = config_file_path().and_then(|path| fs::read_to_string(path).ok()) else {
		return Some(build_activity(DEFAULT_STATE, DEFAULT_DETAILS, DEFAULT_BUTTON));
	};

	// Some Windows editors and PowerShell's `-Encoding utf8` prepend a BOM, which is not JSON whitespace.
	let body = text.strip_prefix('\u{FEFF}').unwrap_or(text.as_str());

	let (state, details, button) = parse_config(body.as_bytes())?;
	Some(build_activity(state, details, button))
}

/// Parses `{"state": "...", "details": "...", "button": "..."}` where every value is a
/// string. Returns the raw string bodies (between the quotes, escapes untouched).
/// Other keys are ignored as long as their value is a string too.
fn parse_config(t: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
	let mut i = 0usize;
	let (mut state, mut details, mut button) = (None, None, None);

	eat(t, &mut i, b'{')?;
	loop {
		let key = string(t, &mut i)?;
		eat(t, &mut i, b':')?;
		let val = string(t, &mut i)?;

		match key {
			b"state" => state = Some(val),
			b"details" => details = Some(val),
			b"button" => button = Some(val),
			_ => {}
		}

		ws(t, &mut i);
		match *t.get(i)? {
			b',' => i += 1,
			b'}' => break,
			_ => return None,
		}
	}

	Some((state?, details?, button?))
}

fn ws(t: &[u8], i: &mut usize) {
	while *i < t.len() && t[*i].is_ascii_whitespace() {
		*i += 1;
	}
}

/// Skips whitespace, then consumes exactly the byte `c`.
fn eat(t: &[u8], i: &mut usize, c: u8) -> Option<()> {
	ws(t, i);

	if t.get(*i) == Some(&c) {
		*i += 1;
		Some(())
	} else {
		None
	}
}

/// Reads a JSON string and returns its body, still escaped. Rejects anything that is not
/// a legal JSON string body (raw control characters, bad escapes, short \u escapes).
fn string<'a>(t: &'a [u8], i: &mut usize) -> Option<&'a [u8]> {
	eat(t, i, b'"')?;
	let start = *i;

	loop {
		let c = *t.get(*i)?;
		*i += 1;

		match c {
			b'"' => return Some(&t[start..*i - 1]),
			b'\\' => {
				let e = *t.get(*i)?;
				*i += 1;

				match e {
					b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
					b'u' => {
						for _ in 0..4 {
							if !t.get(*i)?.is_ascii_hexdigit() {
								return None;
							}
							*i += 1;
						}
					}
					_ => return None,
				}
			}
			0..=0x1f => return None,
			_ => {}
		}
	}
}
