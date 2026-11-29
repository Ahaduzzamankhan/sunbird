//! Downloads through `WinHTTP`, which follows the system proxy and TLS store.
//! A hidden `curl.exe` child is one of the dropper patterns Defender flags.

use std::{
   cell::UnsafeCell,
   ffi::c_void,
   fs::File,
   io::{
      self,
      BufWriter,
      Write as _,
   },
   path::Path,
   ptr,
   slice,
   sync::{
      Condvar,
      Mutex,
   },
   time::{
      Duration,
      Instant,
   },
};

use misstep::ResultExt as _;

const ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const FLAG_SECURE: u32 = 0x0080_0000;
const FLAG_ASYNC: u32 = 0x1000_0000;
const QUERY_STATUS_CODE_NUMBER: u32 = 0x13 | 0x2000_0000;
const OPTION_IPV6_FAST_FALLBACK: u32 = 140;
const CALLBACK_SEND_COMPLETE: u32 = 0x0040_0000;
const CALLBACK_HEADERS_AVAILABLE: u32 = 0x0002_0000;
const CALLBACK_READ_COMPLETE: u32 = 0x0008_0000;
const CALLBACK_REQUEST_ERROR: u32 = 0x0020_0000;
const CALLBACK_HANDLE_CLOSING: u32 = 0x0000_0800;
const CALLBACK_ALL_NOTIFICATIONS: u32 = 0xffff_ffff;
const READ_CHUNK: usize = 64 << 10;
/// `version.json` is a few KiB; anything near this is not it.
const TEXT_LIMIT: usize = 4 << 20;
/// A loader is a couple of MB, and the launcher writes what it gets to disk.
const DOWNLOAD_LIMIT: usize = 64 << 20;

#[link(name = "winhttp")]
unsafe extern "system" {
   fn WinHttpOpen(
      agent: *const u16,
      access: u32,
      proxy: *const u16,
      bypass: *const u16,
      flags: u32,
   ) -> *mut c_void;
   fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
   fn WinHttpSetTimeouts(
      handle: *mut c_void,
      resolve: i32,
      connect: i32,
      send: i32,
      receive: i32,
   ) -> i32;
   fn WinHttpSetOption(handle: *mut c_void, option: u32, buffer: *const c_void, len: u32) -> i32;
   fn WinHttpConnect(
      session: *mut c_void,
      host: *const u16,
      port: u16,
      reserved: u32,
   ) -> *mut c_void;
   fn WinHttpOpenRequest(
      connect: *mut c_void,
      verb: *const u16,
      object: *const u16,
      version: *const u16,
      referrer: *const u16,
      accept: *const *const u16,
      flags: u32,
   ) -> *mut c_void;
   fn WinHttpSendRequest(
      request: *mut c_void,
      headers: *const u16,
      headers_len: u32,
      body: *const c_void,
      body_len: u32,
      total_len: u32,
      context: usize,
   ) -> i32;
   fn WinHttpReceiveResponse(request: *mut c_void, reserved: *mut c_void) -> i32;
   fn WinHttpQueryHeaders(
      request: *mut c_void,
      level: u32,
      name: *const u16,
      buffer: *mut c_void,
      len: *mut u32,
      index: *mut u32,
   ) -> i32;
   fn WinHttpReadData(request: *mut c_void, buffer: *mut c_void, len: u32, read: *mut u32) -> i32;
   fn WinHttpSetStatusCallback(
      session: *mut c_void,
      callback: Option<StatusCallback>,
      flags: u32,
      reserved: usize,
   ) -> usize;
}

#[repr(C)]
struct AsyncResult {
   result: usize,
   error: u32,
}

type StatusCallback = unsafe extern "system" fn(*mut c_void, usize, u32, *mut c_void, u32);

#[link(name = "kernel32")]
unsafe extern "system" {
   fn GetModuleHandleW(name: *const u16) -> *mut c_void;
   fn FormatMessageW(
      flags: u32,
      source: *const c_void,
      id: u32,
      language: u32,
      buffer: *mut u16,
      size: u32,
      args: *const c_void,
   ) -> u32;
}

struct Handle(*mut c_void);

impl Handle {
   fn new(raw: *mut c_void, call: &str) -> misstep::Result<Self> {
      if raw.is_null() {
         misstep::bail!("{call}: {}", last_error());
      }
      Ok(Self(raw))
   }
}

impl Drop for Handle {
   fn drop(&mut self) {
      // SAFETY: a live handle this guard owns.
      unsafe { WinHttpCloseHandle(self.0) };
   }
}

fn check(ok: i32, call: &str) -> misstep::Result<()> {
   if ok == 0 {
      misstep::bail!("{call}: {}", last_error());
   }
   Ok(())
}

/// The thread's last error. `WinHTTP` words its codes (12000 to 12999) in the message table of
/// `winhttp.dll`, which `io::Error` never reads.
fn last_error() -> String {
   const FORMAT_MESSAGE_IGNORE_INSERTS: u32 = 0x0200;
   const FORMAT_MESSAGE_FROM_HMODULE: u32 = 0x0800;

   let err = io::Error::last_os_error();
   let Some(code) = err.raw_os_error().filter(|code| (12000..13000).contains(code)) else {
      return err.to_string();
   };
   let module = wide("winhttp.dll");
   let mut text = [0u16; 512];
   // SAFETY: winhttp.dll is linked so the module handle is live, and `text` holds the 512 units
   // passed as its size.
   let len = unsafe {
      FormatMessageW(
         FORMAT_MESSAGE_FROM_HMODULE | FORMAT_MESSAGE_IGNORE_INSERTS,
         GetModuleHandleW(module.as_ptr()),
         code.cast_unsigned(),
         0,
         text.as_mut_ptr(),
         512,
         ptr::null(),
      )
   };
   text
      .get(..len as usize)
      .filter(|words| !words.is_empty())
      .map_or_else(
         || err.to_string(),
         |words| format!("{} (os error {code})", String::from_utf16_lossy(words).trim_end()),
      )
}

fn wide(text: &str) -> Vec<u16> {
   text.encode_utf16().chain([0]).collect()
}

struct CallbackState {
   inner: Mutex<CallbackInner>,
   done: Condvar,
   buffer: UnsafeCell<[u8; READ_CHUNK]>,
}

struct CallbackInner {
   completed: bool,
   closing: bool,
   error: Option<u32>,
   read: usize,
}

// SAFETY: WinHTTP writes `buffer` before the callback publishes `completed`
// under `inner`, and `get` reads it only after acquiring `inner`.
unsafe impl Sync for CallbackState {}

impl CallbackState {
   fn new() -> Self {
      Self {
         inner: Mutex::new(CallbackInner {
            completed: false,
            closing: false,
            error: None,
            read: 0,
         }),
         done: Condvar::new(),
         buffer: UnsafeCell::new([0; READ_CHUNK]),
      }
   }

   fn wait(
      &self,
      deadline: Instant,
      limit: Duration,
      url: &str,
      what: &str,
   ) -> misstep::Result<()> {
      let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
      while !inner.completed && !inner.closing {
         let left = deadline.saturating_duration_since(Instant::now());
         if left.is_zero() {
            misstep::bail!("{url} took over {} s in {what}", limit.as_secs());
         }
         let (next, _) = self
            .done
            .wait_timeout(inner, left)
            .unwrap_or_else(|err| err.into_inner());
         inner = next;
      }
      if inner.closing && !inner.completed {
         misstep::bail!("{url} closed during {what}");
      }
      inner.completed = false;
      if let Some(code) = inner.error.take() {
         misstep::bail!("{url}: {what} failed with WinHTTP error {code}");
      }
      Ok(())
   }

   fn wait_closing(&self, timeout: Duration) -> bool {
      let until = Instant::now() + timeout;
      let mut inner = self.inner.lock().unwrap_or_else(|err| err.into_inner());
      while !inner.closing {
         let left = until.saturating_duration_since(Instant::now());
         if left.is_zero() {
            return false;
         }
         let (next, _) = self
            .done
            .wait_timeout(inner, left)
            .unwrap_or_else(|err| err.into_inner());
         inner = next;
      }
      true
   }
}

unsafe extern "system" fn on_status(
   _handle: *mut c_void,
   context: usize,
   status: u32,
   info: *mut c_void,
   _len: u32,
) {
   if context == 0 {
      return;
   }
   // SAFETY: the context is the live `CallbackState` passed to
   // `WinHttpSendRequest`, kept alive until HANDLE_CLOSING is observed.
   let state = unsafe { &*(context as *const CallbackState) };
   match status {
      CALLBACK_SEND_COMPLETE | CALLBACK_HEADERS_AVAILABLE | CALLBACK_READ_COMPLETE => {
         let mut inner = state.inner.lock().unwrap_or_else(|err| err.into_inner());
         if status == CALLBACK_READ_COMPLETE {
            // SAFETY: READ_COMPLETE supplies an `AsyncResult` in `info`.
            let result = unsafe { &*info.cast::<AsyncResult>() };
            inner.read = result.result;
            if result.error != 0 {
               inner.error = Some(result.error);
            }
         }
         inner.completed = true;
         drop(inner);
         state.done.notify_all();
      },
      CALLBACK_REQUEST_ERROR => {
         // SAFETY: REQUEST_ERROR supplies an `AsyncResult` in `info`.
         let result = unsafe { &*info.cast::<AsyncResult>() };
         let mut inner = state.inner.lock().unwrap_or_else(|err| err.into_inner());
         inner.error = Some(result.error);
         inner.completed = true;
         drop(inner);
         state.done.notify_all();
      },
      CALLBACK_HANDLE_CLOSING => {
         let mut inner = state.inner.lock().unwrap_or_else(|err| err.into_inner());
         inner.closing = true;
         drop(inner);
         state.done.notify_all();
      },
      _ => {},
   }
}

struct AsyncGuard {
   request: *mut c_void,
   state: *mut CallbackState,
}

impl Drop for AsyncGuard {
   fn drop(&mut self) {
      // SAFETY: the request is live and every initiating call returned before
      // this drop runs, so no operation is left in flight on the handle.
      unsafe { WinHttpCloseHandle(self.request) };
      // SAFETY: the callback context stays alive until HANDLE_CLOSING.
      let state = unsafe { &*self.state };
      if !state.wait_closing(Duration::from_secs(5)) {
         // A callback may still hold the context, so leak it rather than free
         // memory under it.
         return;
      }
      // SAFETY: HANDLE_CLOSING means no callback can reference the state.
      unsafe { drop(Box::from_raw(self.state)) };
   }
}

/// `url`'s body as text, within `limit` and [`TEXT_LIMIT`].
pub fn text(url: &str, limit: Duration) -> misstep::Result<String> {
   let mut body = Vec::new();
   get(url, limit, TEXT_LIMIT, |chunk| {
      body.extend_from_slice(chunk);
      Ok(())
   })?;
   Ok(String::from_utf8(body).context("the response is not UTF-8")?)
}

/// Writes `url`'s body to `dest`, within `limit`.
pub fn download(url: &str, dest: &Path, limit: Duration) -> misstep::Result<()> {
   let mut file = BufWriter::new(File::create(dest).context("creating the download")?);
   get(url, limit, DOWNLOAD_LIMIT, |chunk| {
      Ok(file.write_all(chunk).context("writing the download")?)
   })?;
   Ok(file.flush().context("writing the download")?)
}

struct Target<'url> {
   secure: bool,
   host:   &'url str,
   port:   u16,
   path:   &'url str,
}

impl<'url> Target<'url> {
   fn parse(url: &'url str) -> misstep::Result<Self> {
      let (secure, rest) = match url.split_once("://") {
         Some(("https", rest)) => (true, rest),
         Some(("http", rest)) => (false, rest),
         _ => misstep::bail!("{url} is not an http(s) URL"),
      };
      let (authority, path) = rest.find('/').map_or((rest, "/"), |at| rest.split_at(at));
      // WinHTTP connects to a bare host and port. A query with no path, a
      // user, or an empty authority is refused here instead of handed to it.
      if authority.is_empty() || authority.contains(['?', '#', '@']) {
         misstep::bail!("{url} has no plain host");
      }
      // Bracketed IPv6 must be split at ']' before looking for a port:
      // its address itself contains colons.
      let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
         let Some(close) = bracketed.find(']') else {
            misstep::bail!("{url} has an invalid bracketed IPv6 host");
         };
         let host = &bracketed[..close];
         let suffix = &bracketed[close + 1..];
         let port = if suffix.is_empty() {
            if secure { 443 } else { 80 }
         } else if let Some(port) = suffix.strip_prefix(':') {
            port.parse::<u16>().context("the URL's port")?
         } else {
            misstep::bail!("{url} has an invalid authority suffix");
         };
         (host, port)
      } else {
         match authority.rsplit_once(':') {
            Some((host, port)) => {
               if host.contains(':') {
                  misstep::bail!("{url} has an unbracketed IPv6 host");
               }
               (host, port.parse::<u16>().context("the URL's port")?)
            },
            None => (authority, if secure { 443 } else { 80 }),
         }
      };
      if host.is_empty() {
         misstep::bail!("{url} has no host");
      }
      Ok(Self {
         secure,
         host,
         port,
         path,
      })
   }
}

/// GETs `url`, handing the body to `sink`. One absolute deadline covers every
/// phase: each completion is awaited with what is left, and an expired deadline
/// closes the request handle instead of starting another operation on it.
#[expect(clippy::too_many_lines, reason = "one WinHTTP request, opened to closed")]
fn get(
   url: &str,
   limit: Duration,
   cap: usize,
   mut sink: impl FnMut(&[u8]) -> misstep::Result<()>,
) -> misstep::Result<()> {
   let deadline = Instant::now() + limit;
   let target = Target::parse(url)?;
   let agent = wide("Sunbird");
   // SAFETY: `agent` is NUL-terminated.
   let session = Handle::new(
      unsafe {
         WinHttpOpen(
            agent.as_ptr(),
            ACCESS_TYPE_AUTOMATIC_PROXY,
            ptr::null(),
            ptr::null(),
            FLAG_ASYNC,
         )
      },
      "WinHttpOpen",
   )?;
   // SAFETY: a live session and a callback with the documented signature.
   if unsafe { WinHttpSetStatusCallback(session.0, Some(on_status), CALLBACK_ALL_NOTIFICATIONS, 0) }
      == usize::MAX
   {
      misstep::bail!("WinHttpSetStatusCallback: {}", last_error());
   }
   // Only the deadline in this function bounds the request, not WinHTTP's own
   // per-operation timeouts.
   // SAFETY: a live session.
   check(
      unsafe { WinHttpSetTimeouts(session.0, 0, 0, 0, 0) },
      "WinHttpSetTimeouts",
   )?;
   let fast_fallback = 1u32;
   // Older Windows rejects the option, so the result is ignored.
   // SAFETY: a live session and a 4-byte BOOL.
   unsafe {
      WinHttpSetOption(
         session.0,
         OPTION_IPV6_FAST_FALLBACK,
         (&raw const fast_fallback).cast(),
         4,
      );
   }
   let host = wide(target.host);
   // SAFETY: a live session and a NUL-terminated host.
   let connect = Handle::new(
      unsafe { WinHttpConnect(session.0, host.as_ptr(), target.port, 0) },
      "WinHttpConnect",
   )?;
   let (verb, path) = (wide("GET"), wide(target.path));
   // SAFETY: a live connection and NUL-terminated strings.
   let raw_request = unsafe {
      WinHttpOpenRequest(
         connect.0,
         verb.as_ptr(),
         path.as_ptr(),
         ptr::null(),
         ptr::null(),
         ptr::null(),
         if target.secure { FLAG_SECURE } else { 0 },
      )
   };
   if raw_request.is_null() {
      misstep::bail!("WinHttpOpenRequest: {}", last_error());
   }
   let state = Box::into_raw(Box::new(CallbackState::new()));
   // SAFETY: the state is the callback context and stays alive until `guard`
   // drops after HANDLE_CLOSING.
   let guard = AsyncGuard {
      request: raw_request,
      state,
   };
   // SAFETY: a live request, no headers or body, and a live callback context.
   check(
      unsafe {
         WinHttpSendRequest(
            guard.request,
            ptr::null(),
            0,
            ptr::null(),
            0,
            0,
            guard.state as usize,
         )
      },
      "WinHttpSendRequest",
   )?;
   // SAFETY: `guard.state` is alive until HANDLE_CLOSING.
   unsafe { &*guard.state }.wait(deadline, limit, url, "WinHttpSendRequest")?;
   // SAFETY: the request was sent.
   check(
      unsafe { WinHttpReceiveResponse(guard.request, ptr::null_mut()) },
      "WinHttpReceiveResponse",
   )?;
   // SAFETY: `guard.state` is alive until HANDLE_CLOSING.
   unsafe { &*guard.state }.wait(deadline, limit, url, "WinHttpReceiveResponse")?;

   let mut status = 0u32;
   let mut len = 4u32;
   // SAFETY: `status` holds the `len` bytes the numeric query writes.
   check(
      unsafe {
         WinHttpQueryHeaders(
            guard.request,
            QUERY_STATUS_CODE_NUMBER,
            ptr::null(),
            (&raw mut status).cast(),
            &raw mut len,
            ptr::null_mut(),
         )
      },
      "WinHttpQueryHeaders",
   )?;
   if !(200..300).contains(&status) {
      misstep::bail!("{url}: HTTP {status}");
   }

   let mut total = 0usize;
   loop {
      let state = unsafe { &*guard.state };
      // SAFETY: `buffer` lives in `state` until `guard` drops after closing.
      let buffer = state.buffer.get().cast::<u8>();
      // SAFETY: a live request with a buffer that outlives the read. An async
      // read reports its length through READ_COMPLETE, not an out parameter.
      check(
         unsafe {
            WinHttpReadData(
               guard.request,
               buffer.cast(),
               u32::try_from(READ_CHUNK).unwrap_or(u32::MAX),
               ptr::null_mut(),
            )
         },
         "WinHttpReadData",
      )?;
      state.wait(deadline, limit, url, "WinHttpReadData")?;
      let read = state
         .inner
         .lock()
         .unwrap_or_else(|err| err.into_inner())
         .read;
      // SAFETY: WinHTTP wrote `read` bytes into `buffer` before publishing
      // READ_COMPLETE, which `wait` synchronized with.
      let chunk = unsafe { slice::from_raw_parts(buffer, read) };
      if read == 0 {
         return Ok(());
      }
      total = total.saturating_add(read);
      if total > cap {
         misstep::bail!("{url} is larger than {cap} bytes");
      }
      sink(chunk)?;
   }
}

#[cfg(test)]
mod tests {
   use super::Target;

   #[test]
   fn parses_the_urls_the_launcher_fetches() {
      let loader =
         Target::parse("https://assets.sunbird.tools/plugins/phoenix-windows-x86_64.dll").unwrap();
      assert!(loader.secure);
      assert_eq!(loader.host, "assets.sunbird.tools");
      assert_eq!(loader.port, 443);
      assert_eq!(loader.path, "/plugins/phoenix-windows-x86_64.dll");

      let local = Target::parse("http://127.0.0.1:8765/version.json").unwrap();
      assert!(!local.secure);
      assert_eq!((local.host, local.port), ("127.0.0.1", 8765));
      assert_eq!(local.path, "/version.json");

      let bare = Target::parse("https://127.0.0.1").unwrap();
      assert_eq!((bare.host, bare.port, bare.path), ("127.0.0.1", 443, "/"));

      let v6 = Target::parse("https://[::1]:8443/x").unwrap();
      assert_eq!((v6.host, v6.port), ("::1", 8443));

      let bare_v6 = Target::parse("https://[::1]/version.json").unwrap();
      assert_eq!((bare_v6.host, bare_v6.port), ("::1", 443));
      assert_eq!(bare_v6.path, "/version.json");
   }

   #[cfg(windows)]
   #[test]
   fn slow_response_cannot_outlive_the_overall_deadline() {
      use std::{
         io::{Read, Write},
         net::TcpListener,
         sync::mpsc,
         thread,
         time::{Duration, Instant},
      };

      let listener = TcpListener::bind("127.0.0.1:0").unwrap();
      let address = listener.local_addr().unwrap();
      let (headers_tx, headers_rx) = mpsc::channel();
      let (release_tx, release_rx) = mpsc::channel();
      let server = thread::spawn(move || {
         let (mut stream, _) = listener.accept().unwrap();
         let mut request = [0u8; 1024];
         let _ = stream.read(&mut request);
         let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
         );
         let _ = stream.flush();
         let _ = headers_tx.send(());
         // Keep the body withheld until the client has returned. The bounded
         // wait also releases the client if the timeout regresses to infinite.
         let _ = release_rx.recv_timeout(Duration::from_secs(8));
         let _ = stream.write_all(b"x");
      });

      let started = Instant::now();
      let result = super::get(
         &format!("http://{address}/slow"),
         Duration::from_secs(2),
         1024,
         |_| Ok(()),
      );
      let elapsed = started.elapsed();
      let _ = release_tx.send(());
      let error = result.unwrap_err().to_string();
      assert!(
         headers_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
         "the server never sent the response headers"
      );
      assert!(
         error.contains("took over 2 s in WinHttpReadData"),
         "the body read was not reached: {error}"
      );
      // The body only arrives when the server's eight-second wait expires,
      // so a deadline error here proves the read was reached and bounded.
      assert!(
         elapsed < Duration::from_secs(5),
         "request exceeded its overall deadline: {elapsed:?}"
      );
      server.join().unwrap();
   }

   #[cfg(windows)]
   #[test]
   fn a_trickling_header_cannot_outlive_the_overall_deadline() {
      use std::{
         io::{Read, Write},
         net::TcpListener,
         sync::mpsc,
         thread,
         time::{Duration, Instant},
      };

      let listener = TcpListener::bind("127.0.0.1:0").unwrap();
      let address = listener.local_addr().unwrap();
      let (headers_tx, headers_rx) = mpsc::channel();
      let (release_tx, release_rx) = mpsc::channel();
      let server = thread::spawn(move || {
         let (mut stream, _) = listener.accept().unwrap();
         let mut request = [0u8; 1024];
         let _ = stream.read(&mut request);
         let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nX-Pad: x\r\n");
         let _ = stream.flush();
         let _ = headers_tx.send(());
         // Keep sending header fields, but never the blank line that ends
         // the block. Each field arrives well inside the receive timeout.
         for _ in 0..80 {
            if release_rx.recv_timeout(Duration::from_millis(200)).is_ok() {
               break;
            }
            let _ = stream.write_all(b"X-Pad: x\r\n");
            let _ = stream.flush();
         }
         let _ = stream.write_all(b"\r\nx");
      });

      let started = Instant::now();
      let result = super::get(
         &format!("http://{address}/trickle"),
         Duration::from_secs(6),
         1024,
         |_| Ok(()),
      );
      let elapsed = started.elapsed();
      let _ = release_tx.send(());
      // The server must have sent partial headers and the deadline must have
      // expired in the header wait, not in an unrelated operation.
      let error = result.unwrap_err().to_string();
      assert!(
         headers_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
         "the server never sent partial headers"
      );
      assert!(
         error.contains("took over 6 s in WinHttpReceiveResponse"),
         "the request failed for a different reason: {error}"
      );
      assert!(
         elapsed < Duration::from_secs(8),
         "the header wait outlived the deadline: {elapsed:?}"
      );
      server.join().unwrap();
   }

   #[cfg(windows)]
   #[test]
   fn a_silent_header_cannot_outlive_the_overall_deadline() {
      use std::{
         io::{Read, Write},
         net::TcpListener,
         sync::mpsc,
         thread,
         time::{Duration, Instant},
      };

      let listener = TcpListener::bind("127.0.0.1:0").unwrap();
      let address = listener.local_addr().unwrap();
      let (headers_tx, headers_rx) = mpsc::channel();
      let (release_tx, release_rx) = mpsc::channel();
      let server = thread::spawn(move || {
         let (mut stream, _) = listener.accept().unwrap();
         let mut request = [0u8; 1024];
         let _ = stream.read(&mut request);
         // One partial header block, then silence. WinHTTP only notices the
         // expired header timeout when another read times out.
         let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nX-Pad: x\r\n");
         let _ = stream.flush();
         let _ = headers_tx.send(());
         let _ = release_rx.recv_timeout(Duration::from_secs(16));
         let _ = stream.write_all(b"\r\nx");
      });

      let started = Instant::now();
      let result = super::get(
         &format!("http://{address}/silent"),
         Duration::from_secs(6),
         1024,
         |_| Ok(()),
      );
      let elapsed = started.elapsed();
      let _ = release_tx.send(());
      let error = result.unwrap_err().to_string();
      assert!(
         headers_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
         "the server never sent partial headers"
      );
      assert!(
         error.contains("took over 6 s in WinHttpReceiveResponse"),
         "the request failed for a different reason: {error}"
      );
      assert!(
         elapsed < Duration::from_secs(8),
         "the silent header wait outlived the deadline: {elapsed:?}"
      );
      server.join().unwrap();
   }

   #[cfg(windows)]
   #[test]
   fn a_fast_response_succeeds_within_a_short_budget() {
      use std::{
         io::{Read, Write},
         net::TcpListener,
         thread,
         time::Duration,
      };

      let listener = TcpListener::bind("127.0.0.1:0").unwrap();
      let address = listener.local_addr().unwrap();
      let server = thread::spawn(move || {
         let (mut stream, _) = listener.accept().unwrap();
         let mut request = [0u8; 1024];
         let _ = stream.read(&mut request);
         let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
         );
         let _ = stream.flush();
      });

      let mut body = Vec::new();
      super::get(
         &format!("http://{address}/fast"),
         Duration::from_secs(2),
         1024,
         |chunk| {
            body.extend_from_slice(chunk);
            Ok(())
         },
      )
      .unwrap();
      assert_eq!(body, b"ok".to_vec());
      server.join().unwrap();
   }

   #[test]
   fn refuses_urls_winhttp_cannot_connect_to() {
      for bad in [
         "ftp://assets.sunbird.tools/version.json",
         "https:///version.json",
         "https://assets.sunbird.tools?x=1",
         "https://user@assets.sunbird.tools/version.json",
         "https://[]/x",
         "https://[::1]junk/x",
         "https://2001:db8::1/x",
      ] {
         assert!(Target::parse(bad).is_err(), "{bad}");
      }
   }
}
