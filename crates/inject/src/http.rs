//! Downloads through `WinHTTP`, which follows the system proxy and TLS store.
//! A hidden `curl.exe` child is one of the dropper patterns Defender flags.

use std::{
   ffi::c_void,
   fs::File,
   io::{
      self,
      BufWriter,
      Write as _,
   },
   path::Path,
   ptr,
   time::{
      Duration,
      Instant,
   },
};

use misstep::ResultExt as _;

const ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const FLAG_SECURE: u32 = 0x0080_0000;
const QUERY_STATUS_CODE_NUMBER: u32 = 0x13 | 0x2000_0000;
const OPTION_IPV6_FAST_FALLBACK: u32 = 140;
const OPTION_RECEIVE_RESPONSE_TIMEOUT: u32 = 7;
/// How long a read may wait on a silent connection.
const STALL: Duration = Duration::from_secs(30);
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
}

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

/// The budget left for one blocking call, in milliseconds. Floored at one
/// second because a sub-second value does not time a blocking call out on the
/// Windows runners here (a 150 ms budget let a read wait a full second), and
/// zero would mean no timeout at all.
fn budget_ms(deadline: Instant, limit: Duration, url: &str) -> misstep::Result<u32> {
   let left = deadline.saturating_duration_since(Instant::now());
   if left < Duration::from_millis(1) {
      misstep::bail!("{url} took over {} s", limit.as_secs());
   }
   Ok(u32::try_from(left.min(STALL).as_millis().max(1000)).unwrap_or(u32::MAX))
}

fn set_timeouts(handle: &Handle, ms: i32) -> misstep::Result<()> {
   // SAFETY: a live WinHTTP handle owned by `handle`.
   check(
      unsafe { WinHttpSetTimeouts(handle.0, ms, ms, ms, ms) },
      "WinHttpSetTimeouts",
   )
}

/// Half the remaining budget, at least one second. `WinHTTP` notices an expired
/// response-header timeout only when more data arrives, and can then wait a
/// whole receive timeout before reporting it, so the two timeouts have to
/// share the budget instead of each taking all of it.
fn header_budget_ms(deadline: Instant, limit: Duration, url: &str) -> misstep::Result<u32> {
   let left = deadline.saturating_duration_since(Instant::now());
   // Both timeouts need at least a second to fire on this platform. Refuse to
   // start a header wait that cannot fit them inside the remaining budget.
   if left < Duration::from_secs(2) {
      misstep::bail!("{url} took over {} s", limit.as_secs());
   }
   Ok(u32::try_from(left.as_millis()).unwrap_or(u32::MAX) / 2)
}

/// Points `handle`'s timeouts at what is left of the request's overall
/// deadline.
fn point_timeouts(
   handle: &Handle,
   deadline: Instant,
   limit: Duration,
   url: &str,
) -> misstep::Result<()> {
   let ms = i32::try_from(budget_ms(deadline, limit, url)?).unwrap_or(i32::MAX);
   set_timeouts(handle, ms)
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

/// GETs `url`, handing the body to `sink`. The whole request must finish
/// within `limit`, so a trickling connection cannot hold Discord's start, and
/// the body may not exceed `cap`, so a wrong site cannot fill the disk or the
/// heap.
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
            0,
         )
      },
      "WinHttpOpen",
   )?;
   // SAFETY: a live session.
   point_timeouts(&session, deadline, limit, url)?;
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
   let request = Handle::new(
      unsafe {
         WinHttpOpenRequest(
            connect.0,
            verb.as_ptr(),
            path.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            if target.secure { FLAG_SECURE } else { 0 },
         )
      },
      "WinHttpOpenRequest",
   )?;
   // WinHTTP applies its timeouts per blocking call, so the send and the
   // header wait would each get the whole budget from the session's values.
   // Each phase gets what is left of the overall deadline instead.
   point_timeouts(&request, deadline, limit, url)?;
   // SAFETY: a live request with no headers or body.
   check(
      unsafe { WinHttpSendRequest(request.0, ptr::null(), 0, ptr::null(), 0, 0, 0) },
      "WinHttpSendRequest",
   )?;
   point_timeouts(&request, deadline, limit, url)?;
   // The receive timeout applies to each read, so a server that dribbles
   // header bytes within it can hold the header wait far past the deadline.
   // This option bounds the whole wait; both timeouts share the budget so
   // its late notification cannot push the request over the deadline.
   let header_ms = header_budget_ms(deadline, limit, url)?;
   set_timeouts(&request, i32::try_from(header_ms).unwrap_or(i32::MAX))?;
   // SAFETY: a live request handle and a 4-byte DWORD.
   check(
      unsafe {
         WinHttpSetOption(
            request.0,
            OPTION_RECEIVE_RESPONSE_TIMEOUT,
            (&raw const header_ms).cast(),
            4,
         )
      },
      "WinHttpSetOption",
   )?;
   // SAFETY: the request was sent.
   check(
      unsafe { WinHttpReceiveResponse(request.0, ptr::null_mut()) },
      "WinHttpReceiveResponse",
   )?;
   // The header wait can return success after the budget expired.
   if Instant::now() >= deadline {
      misstep::bail!("{url} took over {} s", limit.as_secs());
   }

   let mut status = 0u32;
   let mut len = 4u32;
   // SAFETY: `status` holds the `len` bytes the numeric query writes.
   check(
      unsafe {
         WinHttpQueryHeaders(
            request.0,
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

   let mut buf = vec![0u8; 64 << 10];
   let mut total = 0usize;
   loop {
      point_timeouts(&request, deadline, limit, url)?;
      // WinHTTP applies receive timeouts per blocking operation. Refresh it
      // before every read so a late read cannot consume the original limit
      // again and run past the request's overall deadline.
      let mut read = 0u32;
      // SAFETY: `buf` holds the `len` bytes asked for.
      check(
         unsafe {
            WinHttpReadData(
               request.0,
               buf.as_mut_ptr().cast(),
               u32::try_from(buf.len()).unwrap_or(u32::MAX),
               &raw mut read,
            )
         },
         "WinHttpReadData",
      )?;
      // A completed synchronous call may have crossed the deadline,
      // including the EOF read. Never report success after the budget expired.
      if Instant::now() >= deadline {
         misstep::bail!("{url} took over {} s", limit.as_secs());
      }
      if read == 0 {
         return Ok(());
      }
      total = total.saturating_add(read as usize);
      if total > cap {
         misstep::bail!("{url} is larger than {cap} bytes");
      }
      sink(&buf[..read as usize])?;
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
         error.contains("WinHttpReadData") && error.contains("12002"),
         "the request failed for a different reason: {error}"
      );
      // The body only arrives when the server's eight-second wait expires,
      // so anything near that wait is a late error rather than the deadline.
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
      // The option must have been set, the server must have sent partial
      // headers, and the failure must be the header wait timing out. Any
      // other error (a rejected option, for instance) passes this test
      // without exercising the deadline.
      let error = result.unwrap_err().to_string();
      assert!(
         headers_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
         "the server never sent partial headers"
      );
      assert!(
         error.contains("took over 6 s")
            || (error.contains("WinHttpReceiveResponse") && error.contains("12002")),
         "the request failed for a different reason: {error}"
      );
      // The header block only completes after the server releases the body,
      // so a failure there is a late error rather than the deadline.
      assert!(
         elapsed < Duration::from_secs(20),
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
         error.contains("took over 6 s")
            || (error.contains("WinHttpReceiveResponse") && error.contains("12002")),
         "the request failed for a different reason: {error}"
      );
      assert!(
         elapsed < Duration::from_secs(20),
         "the silent header wait outlived the deadline: {elapsed:?}"
      );
      server.join().unwrap();
   }

   #[cfg(windows)]
   #[test]
   fn a_budget_under_two_seconds_does_not_start_the_header_wait() {
      use std::{
         io::{Read, Write},
         net::TcpListener,
         sync::mpsc,
         thread,
         time::{Duration, Instant},
      };

      let listener = TcpListener::bind("127.0.0.1:0").unwrap();
      let address = listener.local_addr().unwrap();
      let (release_tx, release_rx) = mpsc::channel();
      let server = thread::spawn(move || {
         let (mut stream, _) = listener.accept().unwrap();
         let mut request = [0u8; 1024];
         let _ = stream.read(&mut request);
         let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n");
         let _ = stream.flush();
         let _ = release_rx.recv_timeout(Duration::from_secs(2));
      });

      let started = Instant::now();
      let result = super::get(
         &format!("http://{address}/short"),
         Duration::from_millis(500),
         1024,
         |_| Ok(()),
      );
      let elapsed = started.elapsed();
      let _ = release_tx.send(());
      let error = result.unwrap_err().to_string();
      assert!(
         error.contains("took over 0 s"),
         "the request failed for a different reason: {error}"
      );
      assert!(
         elapsed < Duration::from_secs(1),
         "a short budget still blocked: {elapsed:?}"
      );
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
