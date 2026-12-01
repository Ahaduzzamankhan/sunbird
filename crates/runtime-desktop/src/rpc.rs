//! Discord RPC compatibility: local applications connect to this process's
//! `discord-ipc-{n}` endpoint, and the activity they set joins Phoenix's
//! presence. The endpoint is only started on desktop, only on loopback local
//! IPC, and only after Phoenix has a signed-in session to answer `READY` with.
//!
//! Phoenix sends its presence on connect and whenever the user's status
//! changes, so an activity set here replaces the activity list on the next
//! such update rather than being pushed immediately.
//!
//! Every activity is also mirrored to Phoenix's own RPC endpoint, which is the
//! one bound just after ours. That server updates the client's local presence
//! and resolves asset keys to the ids its profile card draws, so the activity
//! shows on the owner's profile and not only on other clients.

use std::{
   collections::BTreeMap,
   sync::{
      Arc,
      Mutex,
      Once,
      PoisonError,
      mpsc::{
         self,
         Sender,
      },
   },
   time::Duration,
};

use phoenix_rpc::{
   Config,
   ReadyUser,
   Server,
   Sink,
   client::Client,
};
use serde_json::Value;

use crate::{
   discord,
   gateway_send,
};

/// How long a missing endpoint is retried: an old Discord client may still be
/// releasing its pipes while Phoenix starts.
const BIND_ATTEMPTS: u32 = 12;
const BIND_RETRY: Duration = Duration::from_secs(5);
/// Application names are small and never change for an id.
const NAMES_KEPT: usize = 32;

struct DesktopSink {
   /// Phoenix's own endpoint, when this process owns the one before it.
   host: Option<String>,
}

impl Sink for DesktopSink {
   fn ready(&self, _client_id: &str) -> Option<ReadyUser> {
      self_user()
   }

   fn application_name(&self, client_id: &str) -> Option<String> {
      application_name(client_id)
   }

   fn set_activity(&self, client_id: &str, activity: Option<Value>) -> Result<(), String> {
      if let Some(host) = self.host.as_deref() {
         forward(host, client_id, activity.clone());
      }
      publish(client_id, activity);
      Ok(())
   }
}

/// Starts the local RPC endpoint once per process.
pub fn start() {
   static STARTED: Once = Once::new();
   STARTED.call_once(|| {
      let spawned = std::thread::Builder::new()
         .name("phoenix-rpc".to_owned())
         .spawn(|| {
            let mut attempt = 0;
            loop {
               match Server::bind(Config::default()) {
                  Ok(server) => {
                     log::info!("rpc: listening on {}", server.endpoint());
                     let host = phoenix_rpc::transport::next_endpoint(server.endpoint());
                     if let Some(host) = &host {
                        log::info!("rpc: mirroring activities to {host}");
                     } else {
                        log::warn!("rpc: no host endpoint after {}, the local profile stays empty", server.endpoint());
                     }
                     let sink: Arc<dyn Sink> = Arc::new(DesktopSink { host });
                     server.serve(&sink);
                     return;
                  }
                  Err(err) => {
                     attempt += 1;
                     if attempt == 1 {
                        log::info!("rpc: {err}, retrying");
                     }
                     if attempt >= BIND_ATTEMPTS {
                        log::warn!("rpc: {err}, local apps cannot set rich presence");
                        return;
                     }
                     std::thread::sleep(BIND_RETRY);
                  }
               }
            }
         });
      if let Err(err) = spawned {
         log::warn!("rpc: could not start the server thread: {err}");
         // No thread will accept, so give the name back.
         phoenix_rpc::release_prebound();
      }
   });
}

/// The activities of every connected RPC application, by its id.
static ACTIVITIES: Mutex<BTreeMap<String, Value>> = Mutex::new(BTreeMap::new());

struct Request {
   activity: Option<Value>,
}

struct Forwarder {
   requests: Sender<Request>,
}

/// One mirrored connection per application id, so Phoenix's server keeps each
/// application's activity until that application clears or disconnects.
static FORWARDERS: Mutex<BTreeMap<String, Forwarder>> = Mutex::new(BTreeMap::new());

fn forward(host: &str, client_id: &str, activity: Option<Value>) {
   let mut forwarders = FORWARDERS.lock().unwrap_or_else(PoisonError::into_inner);
   // A clear with no mirror has nothing to tell the host.
   if activity.is_none() && !forwarders.contains_key(client_id) {
      return;
   }
   if !forwarders.contains_key(client_id) {
      let Some(forwarder) = Forwarder::start(host, client_id) else {
         log::debug!("rpc: could not start a mirror for {client_id}");
         return;
      };
      forwarders.insert(client_id.to_owned(), forwarder);
   }
   let clear = activity.is_none();
   let sent = forwarders
      .get(client_id)
      .is_some_and(|forwarder| forwarder.requests.send(Request { activity }).is_ok());
   if !sent || clear {
      // Dropping the sender retires the worker once it has sent the clear, so
      // each application id does not keep a thread and a host connection.
      forwarders.remove(client_id);
   }
}

impl Forwarder {
   fn start(host: &str, client_id: &str) -> Option<Self> {
      let (requests, waiting) = mpsc::channel();
      let host = host.to_owned();
      let client_id = client_id.to_owned();
      std::thread::Builder::new()
         .name("phoenix-rpc-host".to_owned())
         .spawn(move || serve(&host, &client_id, &waiting))
         .ok()
         .map(|_| Self { requests })
   }
}

fn serve(host: &str, client_id: &str, waiting: &mpsc::Receiver<Request>) {
   let mut client = None;
   while let Ok(request) = waiting.recv() {
      let args = serde_json::json!({
         "pid": std::process::id(),
         "activity": request.activity,
      });
      // A failed connect or a dropped host is retried on the next request
      // instead of ending the worker, so the mirror survives a restart.
      let mut sent = false;
      for _ in 0..2 {
         if client.is_none() {
            client = connect_host(host, client_id);
         }
         let Some(active) = client.as_mut() else {
            break;
         };
         if active.command("SET_ACTIVITY", &args).is_ok() {
            sent = true;
            break;
         }
         log::debug!("rpc: the host dropped {client_id}'s activity");
         client = None;
      }
      if sent {
         // Phoenix applied it, so the next presence carries its asset ids.
         crate::gateway_send::refresh_presence();
      }
   }
}

/// A host connection that is signed in as us. The mirror target is the next
/// endpoint name, so check the owner: another process can hold it.
fn connect_host(host: &str, client_id: &str) -> Option<Client> {
   let mut client = match Client::connect(host) {
      Ok(client) => client,
      Err(err) => {
         log::debug!("rpc: cannot reach the host at {host}: {err}");
         return None;
      }
   };
   let ready = match client.handshake(client_id) {
      Ok(ready) => ready,
      Err(err) => {
         log::debug!("rpc: the host refused {client_id}: {err}");
         return None;
      }
   };
   let ready_user = ready
      .get("data")
      .and_then(|data| data.get("user"))
      .and_then(|user| user.get("id"))
      .and_then(Value::as_str);
   if self_user().is_none_or(|me| ready_user != Some(me.id.as_str())) {
      log::debug!("rpc: {host} is not phoenix's server, not mirroring to it");
      return None;
   }
   Some(client)
}

fn publish(client_id: &str, activity: Option<Value>) {
   let mut activities = ACTIVITIES.lock().unwrap_or_else(PoisonError::into_inner);
   match activity {
      Some(activity) => {
         activities.insert(client_id.to_owned(), activity);
      }
      None => {
         activities.remove(client_id);
      }
   }
   let list = if activities.is_empty() {
      None
   } else {
      Some(Value::Array(activities.values().cloned().collect()))
   };
   gateway_send::set_presence_activities(list);
}

#[derive(serde::Deserialize)]
struct Me {
   id:            String,
   username:      String,
   #[serde(default)]
   discriminator: String,
   #[serde(default)]
   avatar:        Option<String>,
}

/// Phoenix's signed-in user, which Discord's RPC hands a client in `READY`.
/// Without a session the handshake is refused, as Discord's client would not
/// be signed in either.
fn self_user() -> Option<ReadyUser> {
   let response = discord::send("GET", "/users/@me", Vec::new(), Vec::new()).ok()?;
   if !(200..300).contains(&response.status) {
      return None;
   }
   let me: Me = serde_json::from_slice(&response.body).ok()?;
   Some(ReadyUser {
      id: me.id,
      username: me.username,
      discriminator: me.discriminator,
      avatar: me.avatar,
   })
}

static NAMES: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// The application's name, which Discord's own RPC takes from the API so the
/// presence reads "Playing <name>" rather than the numeric id.
fn application_name(client_id: &str) -> Option<String> {
   if let Some((_, name)) = NAMES
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
      .iter()
      .find(|(id, _)| id == client_id)
   {
      return Some(name.clone());
   }
   // Only a real name is cached: a lookup that failed can succeed next time,
   // and caching the failure would pin the numeric id on this application.
   let name = fetch_application_name(client_id)?;
   let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
   if names.len() >= NAMES_KEPT {
      names.remove(0);
   }
   names.push((client_id.to_owned(), name.clone()));
   drop(names);
   Some(name)
}

#[derive(serde::Deserialize)]
struct Application {
   name: String,
}

fn fetch_application_name(client_id: &str) -> Option<String> {
   let path = format!("/applications/{client_id}/rpc");
   let response = discord::send("GET", &path, Vec::new(), Vec::new()).ok()?;
   if !(200..300).contains(&response.status) {
      return None;
   }
   serde_json::from_slice::<Application>(&response.body)
      .ok()
      .map(|application| application.name)
}
