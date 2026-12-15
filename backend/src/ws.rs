//! WebSocket connection registry keyed by meeting id.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

type Connections = HashMap<String, Vec<(u64, UnboundedSender<String>)>>;

#[derive(Clone, Default)]
pub struct WsHub {
    inner: Arc<Mutex<Connections>>,
    next_id: Arc<AtomicU64>,
}

impl WsHub {
    pub fn register(&self, meeting_id: &str, tx: UnboundedSender<String>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.inner.lock().unwrap().entry(meeting_id.to_string()).or_default().push((id, tx));
        id
    }

    pub fn unregister(&self, meeting_id: &str, id: u64) {
        if let Some(list) = self.inner.lock().unwrap().get_mut(meeting_id) {
            list.retain(|(i, _)| *i != id);
        }
    }

    /// Send a JSON message to every client of the meeting; send failures are ignored.
    pub fn send(&self, meeting_id: &str, msg: &Value) {
        let text = msg.to_string();
        if let Some(list) = self.inner.lock().unwrap().get(meeting_id) {
            for (_, tx) in list {
                let _ = tx.send(text.clone());
            }
        }
    }

    pub fn connection_count(&self, meeting_id: &str) -> usize {
        self.inner.lock().unwrap().get(meeting_id).map(Vec::len).unwrap_or(0)
    }
}
