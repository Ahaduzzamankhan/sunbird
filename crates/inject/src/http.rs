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
   mem::size_of,
   path::Path,
   ptr,
   slice,
   sync::{
      Arc,
      Condvar,
      Mutex,
      PoisonError,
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
const OPTION_CONTEXT_VALUE: u32 = 45;
const CALLBACK_HEADERS_AVAILABLE: u32 = 0x0002_0000;
const CALLBACK_READ_COMPLETE: u32 = 0x0008_0000;
const CALLBACK_REQUEST_ERROR: u32 = 0x0020_0000;
const CALLBACK_HANDLE_CLOSING: u32 = 0x0000_0800;
const CALLBACK_ALL_NOTIFICATIONS: u32 = 0xffff_ffff;
const READ_CHUNK: usize = 64 << 10;
/// How many callback statuses a deadline error reports.
const RECENT: usize = 8;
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
   buffer: UnsafeCell<Box<[u8]>>,
}

struct CallbackInner {
   /// Completions received and not yet consumed by their phase, as a bitmask.
   seen: u32,
   error: Option<u32>,
   read: usize,
   /// The last few notifications, oldest first, for deadline errors.
   recent: [u32; RECENT],
   count: usize,
}

// SAFETY: WinHTTP writes `buffer` before the callback publishes `seen` under
// `inner`, and `get` reads it only after acquiring `inner`.
unsafe impl Sync for CallbackState {}

impl CallbackState {
   fn new() -> Self {
      Self {
         inner: Mutex::new(CallbackInner {
            seen: 0,
            error: None,
            read: 0,
            recent: [0; RECENT],
            count: 0,
         }),
         done: Condvar::new(),
         buffer: UnsafeCell::new(vec![0; READ_CHUNK].into_boxed_slice()),
      }
   }

   fn wait(
      &self,
      expected: u32,
      deadline: Instant,
      limit: Duration,
      url: &str,
      what: &str,
   ) -> misstep::Result<()> {
      let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
      while inner.seen & expected == 0 && inner.error.is_none() {
         let left = deadline.saturating_duration_since(Instant::now());
         if left.is_zero() {
            misstep::bail!(
               "{url} took over {} s in {what} (callbacks: {})",
               limit.as_secs(),
               history(&inner)
            );
         }
         let (next, _) = self
            .done
            .wait_timeout(inner, left)
            .unwrap_or_else(PoisonError::into_inner);
         inner = next;
      }
      // Consume only the completion this phase was waiting for: notifications
      // can arrive in any order, so a later one must not hide it.
      inner.seen &= !expected;
      if let Some(code) = inner.error.take() {
         misstep::bail!("{url}: {what} failed with WinHTTP error {code}");
      }
      let callbacks = history(&inner);
      drop(inner);
      // A completion can land just before the deadline; never start the next
      // phase on a request whose budget has already expired.
      if Instant::now() >= deadline {
         misstep::bail!(
            "{url} took over {} s in {what} (callbacks: {callbacks})",
            limit.as_secs()
         );
      }
      Ok(())
   }
}

/// The last [`RECENT`] notifications, oldest first, as hex.
fn history(inner: &CallbackInner) -> String {
   let len = inner.count.min(RECENT);
   if len == 0 {
      return "none".to_owned();
   }
   let start = inner.count - len;
   (0..len)
      .map(|i| format!("{:#x}", inner.recent[(start + i) % RECENT]))
      .collect::<Vec<_>>()
      .join(" ")
}

fn note_status(state: &CallbackState, status: u32, info: *mut c_void, len: u32) {
   let mut inner = state.inner.lock().unwrap_or_else(PoisonError::into_inner);
   let slot = inner.count % RECENT;
   inner.recent[slot] = status;
   inner.count += 1;
   match status {
      CALLBACK_SEND_COMPLETE | CALLBACK_HEADERS_AVAILABLE | CALLBACK_READ_COMPLETE => {
         if status == CALLBACK_READ_COMPLETE {
            // READ_COMPLETE reports the byte count in `len`; the bytes are
            // already in the buffer handed to WinHttpReadData.
            inner.read = len as usize;
         }
         inner.seen |= status;
      },
      CALLBACK_REQUEST_ERROR => {
         // SAFETY: REQUEST_ERROR supplies an `AsyncResult` in `info`.
         let result = unsafe { &*info.cast::<AsyncResult>() };
         inner.error = Some(result.error);
      },
      _ => {},
   }
   drop(inner);
   state.done.notify_all();
}

unsafe extern "system" fn on_status(
   _handle: *mut c_void,
   context: usize,
   status: u32,
   info: *mut c_void,
   len: u32,
) {
   if context == 0 {
      return;
   }
   // SAFETY: the context comes from an `Arc::into_raw` held by the request
   // until HANDLE_CLOSING. Increment before using it so this callback keeps
   // the state alive even if `get` has already returned.
   unsafe { Arc::increment_strong_count(context as *const CallbackState) };
   // SAFETY: the increment above gives this callback its own reference.
   let state = unsafe { Arc::from_raw(context as *const CallbackState) };
   note_status(&state, status, info, len);
   if status == CALLBACK_HANDLE_CLOSING {
      // SAFETY: release the reference the request held for its callbacks.
      // No callback follows HANDLE_CLOSING.
      unsafe { drop(Arc::from_raw(context as *const CallbackState)) };
   }
}

struct AsyncGuard {
   request: *mut c_void,
   state: Arc<CallbackState>,
}

impl Drop for AsyncGuard {
   fn drop(&mut self) {
      // SAFETY: the request is live and every initiating call returned before
      // this drop runs, so no operation is left in flight on the handle.
      unsafe { WinHttpCloseHandle(self.request) };
      // The `Arc` field drops after this: callbacks hold their own references
      // until HANDLE_CLOSING, so cleanup never waits past the deadline.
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
   let state = Arc::new(CallbackState::new());
   // SAFETY: `context` belongs to the callbacks and is released at
   // HANDLE_CLOSING; `get` keeps its own reference through `guard`.
   let context = Arc::into_raw(Arc::clone(&state)) as usize;
   let guard = AsyncGuard {
      request: raw_request,
      state,
   };
   // Completion callbacks use the handle's context value, so set it on the
   // request as well as passing it to WinHttpSendRequest.
   // SAFETY: a live request and a buffer holding one DWORD_PTR.
   check(
      unsafe {
         WinHttpSetOption(
            guard.request,
            OPTION_CONTEXT_VALUE,
            (&raw const context).cast(),
            u32::try_from(size_of::<usize>()).unwrap_or(u32::MAX),
         )
      },
      "WinHttpSetOption",
   )?;
   // SAFETY: a live request and a callback with the documented signature.
   if unsafe {
      WinHttpSetStatusCallback(guard.request, Some(on_status), CALLBACK_ALL_NOTIFICATIONS, 0)
   } == usize::MAX
   {
      misstep::bail!("WinHttpSetStatusCallback: {}", last_error());
   }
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
            context,
         )
      },
      "WinHttpSendRequest",
   )?;
   guard
      .state
      .wait(CALLBACK_SEND_COMPLETE, deadline, limit, url, "WinHttpSendRequest")?;
   // SAFETY: the request was sent.
   check(
      unsafe { WinHttpReceiveResponse(guard.request, ptr::null_mut()) },
      "WinHttpReceiveResponse",
   )?;
   guard.state.wait(CALLBACK_HEADERS_AVAILABLE, deadline, limit, url, "WinHttpReceiveResponse")?;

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
      let state = guard.state.as_ref();
      // SAFETY: the boxed buffer lives in `state` until `guard` drops.
      let buffer = unsafe { (*state.buffer.get()).as_mut_ptr() };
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
      state.wait(CALLBACK_READ_COMPLETE, deadline, limit, url, "WinHttpReadData")?;
      let read = state
         .inner
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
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

   #[cfg(windows)]
   #[test]
   fn only_expected_completions_release_a_wait() {
      use std::ptr;

      use super::{
         note_status,
         AsyncResult,
         CallbackState,
         CALLBACK_HEADERS_AVAILABLE,
         CALLBACK_READ_COMPLETE,
         CALLBACK_REQUEST_ERROR,
         CALLBACK_SEND_COMPLETE,
      };

      let state = CallbackState::new();
      // REQUEST_SENT is a notification, not a completion. Starting the
      // response on it would race the send completion required by WinHTTP.
      note_status(&state, 0x20, ptr::null_mut(), 0);
      assert_eq!(state.inner.lock().unwrap().seen, 0);
      note_status(&state, CALLBACK_SEND_COMPLETE, ptr::null_mut(), 0);
      assert_eq!(state.inner.lock().unwrap().seen, CALLBACK_SEND_COMPLETE);
      // A notification that lands after the completion must not hide it; the
      // send phase still has its completion to consume.
      note_status(&state, 0x20, ptr::null_mut(), 0);
      assert_eq!(state.inner.lock().unwrap().seen, CALLBACK_SEND_COMPLETE);
      // Each phase names its own completion, so a send completion cannot stand
      // in for the header completion.
      note_status(&state, CALLBACK_HEADERS_AVAILABLE, ptr::null_mut(), 0);
      assert_eq!(
         state.inner.lock().unwrap().seen,
         CALLBACK_SEND_COMPLETE | CALLBACK_HEADERS_AVAILABLE
      );
      note_status(&state, CALLBACK_READ_COMPLETE, ptr::null_mut(), 9);
      {
         let inner = state.inner.lock().unwrap();
         assert_eq!(
            inner.seen,
            CALLBACK_SEND_COMPLETE | CALLBACK_HEADERS_AVAILABLE | CALLBACK_READ_COMPLETE
         );
         assert_eq!(inner.read, 9);
      }
      let mut failure = AsyncResult {
         result: 3,
         error: 12002,
      };
      note_status(
         &state,
         CALLBACK_REQUEST_ERROR,
         (&raw mut failure).cast(),
         0,
      );
      assert_eq!(state.inner.lock().unwrap().error, Some(12002));
   }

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
      // Windows can withhold SENDREQUEST_COMPLETE until the response begins,
      // so a server that stalls its headers can expire the budget in the send
      // wait instead of the header wait; either way it must be the deadline.
      assert!(
         error.contains("took over 6 s in WinHttp"),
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
      // Windows can withhold SENDREQUEST_COMPLETE until the response begins,
      // so a server that stalls its headers can expire the budget in the send
      // wait instead of the header wait; either way it must be the deadline.
      assert!(
         error.contains("took over 6 s in WinHttp"),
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
