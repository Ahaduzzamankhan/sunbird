//! A small protocol-level client, the equivalent of an application using
//! Discord's RPC libraries. The integration tests drive the server with it.

use std::io;

use serde_json::Value;

use crate::{
   frame::{
      self,
      FrameError,
      Opcode,
   },
   protocol,
   transport::{
      self,
      Stream,
   },
};

pub struct Client {
   stream: Box<dyn Stream>,
}

impl Client {
   pub fn connect(endpoint: &str) -> io::Result<Self> {
      Ok(Self {
         stream: transport::connect(endpoint)?,
      })
   }

   /// Sends the documented handshake and returns the `READY` dispatch.
   pub fn handshake(&mut self, client_id: &str) -> io::Result<Value> {
      let payload = serde_json::json!({
         "v": protocol::RPC_VERSION,
         "client_id": client_id,
      })
      .to_string();
      self.send(Opcode::Handshake, payload.as_bytes())?;
      self.recv_frame()
   }

   /// Sends a command with a fresh nonce and returns the reply.
   pub fn command(&mut self, cmd: &str, args: &Value) -> io::Result<Value> {
      static NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
      let nonce = NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
      let payload = serde_json::json!({
         "cmd": cmd,
         "args": args,
         "nonce": nonce.to_string(),
      });
      self.send(
         Opcode::Frame,
         &serde_json::to_vec(&payload).map_err(invalid_data)?,
      )?;
      self.recv_frame()
   }

   pub fn ping(&mut self, payload: &[u8]) -> io::Result<Vec<u8>> {
      self.send(Opcode::Ping, payload)?;
      let (opcode, body) = self.recv()?;
      if opcode != Opcode::Pong {
         return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the server did not answer a ping with a pong",
         ));
      }
      Ok(body)
   }

   pub fn send(&mut self, opcode: Opcode, payload: &[u8]) -> io::Result<()> {
      frame::write(&mut *self.stream, opcode, payload).map_err(invalid_data)
   }

   pub fn recv(&mut self) -> io::Result<(Opcode, Vec<u8>)> {
      match frame::read(&mut *self.stream) {
         Ok(Some(frame)) => Ok((frame.opcode, frame.payload)),
         Ok(None) => Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the server closed the connection",
         )),
         Err(FrameError::Io(err)) => Err(err),
         Err(err) => Err(invalid_data(err)),
      }
   }

   fn recv_frame(&mut self) -> io::Result<Value> {
      let (opcode, payload) = self.recv()?;
      if opcode != Opcode::Frame {
         return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected a frame, got opcode {}", opcode.as_u32()),
         ));
      }
      serde_json::from_slice(&payload).map_err(invalid_data)
   }
}

fn invalid_data(err: impl std::fmt::Display) -> io::Error {
   io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}
