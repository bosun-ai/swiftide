use crate::apis::configuration::Configuration;
use crate::apis::ingestion_api::ingestion_batch;
use crate::models::{IngestionBatchRequest, IngestionError, IngestionEvent};
use anyhow::Result;
use async_trait::async_trait;
use dyn_clone::DynClone;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::Mutex;

/// How often a single event is sent before it is dropped on retryable failures.
const MAX_SEND_ATTEMPTS: u32 = 3;

#[derive(Debug, Default, Clone)]
pub struct LangfuseBatchManager {
    config: Arc<Configuration>,
    pub batch: Arc<Mutex<Vec<IngestionEvent>>>,
    /// Send attempts per event id, only tracked for events waiting to be retried.
    send_attempts: Arc<Mutex<HashMap<String, u32>>>,
    dropped: Arc<AtomicBool>,
}

#[async_trait]
pub trait BatchManagerTrait: Send + Sync + DynClone {
    async fn add_event(&self, event: IngestionEvent);
    async fn flush(&self) -> anyhow::Result<()>;
    fn boxed(&self) -> Box<dyn BatchManagerTrait + Send + Sync>;
}

dyn_clone::clone_trait_object!(BatchManagerTrait);

impl LangfuseBatchManager {
    pub fn new(config: Configuration) -> Self {
        Self {
            config: Arc::new(config),
            batch: Arc::new(Mutex::new(Vec::new())),
            send_attempts: Arc::default(),

            // Locally track if the manager has been dropped to avoid spawning tasks after drop
            dropped: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn spawn(self) {
        if self.dropped.load(Ordering::Relaxed) {
            tracing::trace!("LangfuseBatchManager has been dropped, not spawning sender task");
            return;
        }

        const BATCH_INTERVAL: Duration = Duration::from_secs(5);

        tokio::spawn(async move {
            loop {
                tokio::time::sleep(BATCH_INTERVAL).await;
                if let Err(e) = self.send_async().await {
                    tracing::error!(
                        error.msg = %e,
                        error.type = %std::any::type_name_of_val(&e),
                        "Failed to send batch to Langfuse"
                    );
                }
            }
        });
    }

    pub async fn flush(&self) -> Result<()> {
        let lock = self.batch.lock().await;
        if !lock.is_empty() {
            drop(lock);
            self.send_async().await?;
        }
        Ok(())
    }

    pub async fn send_async(&self) -> Result<()> {
        tracing::trace!("Sending batch to Langfuse");
        if self.dropped.load(Ordering::Relaxed) {
            tracing::error!("LangfuseBatchManager has been dropped, not sending batch");
            return Ok(());
        }
        let mut batch_guard = self.batch.lock().await;
        if batch_guard.is_empty() {
            return Ok(());
        }

        let batch = std::mem::take(&mut *batch_guard);
        let mut payload = IngestionBatchRequest {
            batch,
            metadata: None, // Optional metadata can be added here if needed
        };

        drop(batch_guard); // Release the lock before making the network call

        let response = ingestion_batch(&self.config, &payload).await?;

        for error in &response.errors {
            tracing::error!(
                id = %error.id,
                status = error.status,
                retryable = is_retryable(error.status),
                message = error.message.as_ref().unwrap_or(&None).as_deref().unwrap_or("No message"),
                error = ?error.error,
                "Partial failure in batch ingestion"
            );
        }

        self.requeue_retryable(&mut payload.batch, &response.errors)
            .await;

        if response.successes.is_empty() && !response.errors.is_empty() {
            anyhow::bail!("Langfuse ingestion failed for all items");
        } else {
            Ok(())
        }
    }

    pub async fn add_event(&self, event: IngestionEvent) {
        self.batch.lock().await.push(event);
    }

    /// Puts events that failed with a retryable status back in front of the pending batch.
    ///
    /// Everything else in `sent` was either accepted or will never be accepted. Each event is
    /// sent at most `MAX_SEND_ATTEMPTS` times, so a persistently failing Langfuse cannot make
    /// the pending batch grow without bound.
    async fn requeue_retryable(&self, sent: &mut Vec<IngestionEvent>, errors: &[IngestionError]) {
        let retryable: HashSet<&str> = errors
            .iter()
            .filter(|error| is_retryable(error.status))
            .map(|error| error.id.as_str())
            .collect();
        let rejected = errors.len() - retryable.len();

        let mut exhausted = 0;
        let mut attempts = self.send_attempts.lock().await;
        sent.retain(|event| {
            let id = event.id();
            if !retryable.contains(id) {
                attempts.remove(id);
                return false;
            }
            let count = attempts.entry(id.to_owned()).or_insert(0);
            *count += 1;
            if *count < MAX_SEND_ATTEMPTS {
                return true;
            }
            attempts.remove(id);
            exhausted += 1;
            false
        });
        drop(attempts);

        if rejected + exhausted > 0 {
            tracing::warn!(
                rejected,
                exhausted,
                "Dropping Langfuse events that will not be retried"
            );
        }

        if !sent.is_empty() {
            tracing::warn!(count = sent.len(), "Retrying failed Langfuse events");
            self.batch.lock().await.splice(0..0, sent.drain(..));
        }
    }
}

/// Langfuse reports per event statuses; only throttling and server errors can succeed later.
fn is_retryable(status: i32) -> bool {
    status == 429 || (500..600).contains(&status)
}

#[async_trait]
impl BatchManagerTrait for LangfuseBatchManager {
    async fn add_event(&self, event: IngestionEvent) {
        self.add_event(event).await;
    }

    async fn flush(&self) -> anyhow::Result<()> {
        self.flush().await
    }

    fn boxed(&self) -> Box<dyn BatchManagerTrait + Send + Sync> {
        Box::new(self.clone())
    }
}

impl Drop for LangfuseBatchManager {
    fn drop(&mut self) {
        if Arc::strong_count(&self.dropped) > 1 {
            // There are other references to this manager, don't flush yet
            return;
        }
        if self.dropped.swap(true, Ordering::SeqCst) {
            // Already dropped
            return;
        }
        let this = self.clone();

        tokio::task::spawn_blocking(move || {
            let handle = tokio::runtime::Handle::current();
            if let Err(e) = handle.block_on(async move { this.flush().await }) {
                tracing::error!("Error flushing LangfuseBatchManager on drop: {:?}", e);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::TraceBody;
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    /// Langfuse answering 207 with every event in the batch failing with `status`.
    async fn langfuse_failing_every_event_with(status: i32) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/public/ingestion"))
            .respond_with(move |request: &Request| {
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let errors: Vec<Value> = body["batch"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|event| json!({ "id": event["id"], "status": status }))
                    .collect();
                ResponseTemplate::new(207)
                    .set_body_json(json!({ "successes": [], "errors": errors }))
            })
            .mount(&server)
            .await;
        server
    }

    fn manager_for(server: &MockServer) -> LangfuseBatchManager {
        LangfuseBatchManager::new(Configuration {
            base_path: server.uri(),
            ..Default::default()
        })
    }

    fn trace_event() -> IngestionEvent {
        IngestionEvent::new_trace_create(TraceBody::default())
    }

    async fn pending_events(manager: &LangfuseBatchManager) -> usize {
        manager.batch.lock().await.len()
    }

    // Include both JSON escapes and multibyte text in the exact wire sizes.
    fn event_of_size(bytes: usize) -> IngestionEvent {
        let mut event = IngestionEvent::new_trace_create(TraceBody {
            name: Some(Some("🦀\n\"".into())),
            ..Default::default()
        });
        let padding = bytes - serde_json::to_vec(&event).unwrap().len();
        let IngestionEvent::TraceCreate(trace) = &mut event else {
            unreachable!()
        };
        let Some(Some(name)) = &mut trace.body.name else {
            unreachable!()
        };
        name.push_str(&"x".repeat(padding));
        event
    }

    fn request_ids(request: &Request) -> Vec<String> {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        body["batch"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["id"].as_str().unwrap().to_owned())
            .collect()
    }

    fn accept(request: &Request) -> ResponseTemplate {
        let successes: Vec<_> = request_ids(request)
            .iter()
            .map(|id| json!({"id": id, "status": 201}))
            .collect();
        ResponseTemplate::new(207).set_body_json(json!({"successes": successes, "errors": []}))
    }

    async fn server_with_limit(limit: usize) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/public/ingestion"))
            .respond_with(move |request: &Request| {
                if request.body.len() > limit {
                    ResponseTemplate::new(413).set_body_string("Payload Too Large")
                } else {
                    accept(request)
                }
            })
            .mount(&server)
            .await;
        server
    }

    async fn enqueue(manager: &LangfuseBatchManager, sizes: &[usize]) -> Vec<String> {
        let mut ids = Vec::new();
        for &size in sizes {
            let event = event_of_size(size);
            ids.push(event.id().to_owned());
            manager.add_event(event).await;
        }
        ids
    }

    #[tokio::test]
    async fn normal_events_are_delivered_in_one_request() {
        let server = server_with_limit(500).await;
        let manager = manager_for(&server);
        let ids = enqueue(&manager, &[200, 200]).await;
        manager.flush().await.unwrap();
        manager.flush().await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(request_ids(&requests[0]), ids);
    }

    #[tokio::test]
    async fn splits_by_serialized_bytes_and_delivers_each_event_once() {
        let server = server_with_limit(3_500_000).await;
        let manager = manager_for(&server);
        let ids = enqueue(&manager, &[1_000_000; 4]).await;
        let result = manager.flush().await;
        let requests = server.received_requests().await.unwrap();
        let sizes: Vec<_> = requests.iter().map(|r| r.body.len()).collect();
        let accepted: Vec<_> = requests
            .iter()
            .filter(|r| r.body.len() <= 3_500_000)
            .flat_map(request_ids)
            .collect();
        eprintln!(
            "Request bytes {sizes:?}, accepted {}/{}",
            accepted.len(),
            ids.len()
        );
        assert_eq!(sizes, [3_000_014, 1_000_012]);
        assert_eq!(accepted, ids);
        result.unwrap();
        assert_eq!(pending_events(&manager).await, 0);
    }

    #[tokio::test]
    async fn counts_the_envelope_and_comma_at_the_exact_limit() {
        let server = server_with_limit(3_500_000).await;
        let manager = manager_for(&server);
        for extra in [0, 1] {
            enqueue(&manager, &[1_000_000, 2_499_987 + extra]).await;
            manager.flush().await.unwrap();
        }
        let requests = server.received_requests().await.unwrap();
        let sizes: Vec<_> = requests.iter().map(|r| r.body.len()).collect();
        assert_eq!(sizes, [3_500_000, 1_000_012, 2_500_000]);
    }

    #[tokio::test]
    async fn skips_only_the_event_too_large_to_send_alone() {
        let server = server_with_limit(3_500_000).await;
        let manager = manager_for(&server);
        let mut ids = enqueue(&manager, &[200, 3_499_989, 200]).await;
        ids.remove(1);
        manager.flush().await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.iter().flat_map(request_ids).collect::<Vec<_>>(),
            ids
        );
        assert_eq!(pending_events(&manager).await, 0);
        assert!(manager.send_attempts.lock().await.is_empty());
    }

    #[tokio::test]
    async fn splits_413_responses_until_only_the_rejected_event_is_left() {
        let server = server_with_limit(500).await;
        let manager = manager_for(&server);
        let ids = enqueue(&manager, &[200, 200, 600, 200]).await;
        manager.flush().await.unwrap();
        manager.flush().await.unwrap();
        let requests = server.received_requests().await.unwrap();
        let sizes: Vec<_> = requests.iter().map(|r| r.body.len()).collect();
        assert_eq!(sizes, [1215, 413, 813, 612, 212]);
        let accepted: Vec<_> = requests
            .iter()
            .filter(|r| r.body.len() <= 500)
            .flat_map(request_ids)
            .collect();
        assert_eq!(accepted, [&ids[..2], &ids[3..]].concat());
        assert!(manager.send_attempts.lock().await.is_empty());
    }

    #[tokio::test]
    async fn single_413_after_throttling_clears_the_retry() {
        let server = MockServer::start().await;
        let manager = manager_for(&server);
        enqueue(&manager, &[200]).await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(413))
            .mount(&server)
            .await;

        assert!(manager.flush().await.is_err());
        assert!(manager.flush().await.is_err());
        manager.flush().await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, requests[1].body);
        assert!(manager.send_attempts.lock().await.is_empty());
    }

    #[tokio::test]
    async fn retries_only_transient_items_and_omits_server_details_from_logs() {
        let server = MockServer::start().await;
        let manager = manager_for(&server);
        let ids = enqueue(&manager, &[200; 4]).await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(207).set_body_json(json!({
            "successes": [{"id": ids[0], "status": 201}],
            "errors": [
                {"id": ids[1], "status": 429},
                {"id": ids[2], "status": 400, "message": "secret-input", "error": {"data": "secret-output"}},
                {"id": ids[3], "status": 503}
            ]
        }))).up_to_n_times(1).mount(&server).await;
        Mock::given(method("POST"))
            .respond_with(accept)
            .mount(&server)
            .await;

        let (reader, writer) = std::io::pipe().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(std::sync::Mutex::new(writer))
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        manager.flush().await.unwrap();
        drop(guard);
        let logs = std::io::read_to_string(reader).unwrap();
        assert!(!logs.is_empty());
        assert!(!logs.contains("secret-"));

        manager.flush().await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(request_ids(&requests[0]), ids);
        assert_eq!(request_ids(&requests[1]), [ids[1].clone(), ids[3].clone()]);
        assert!(manager.send_attempts.lock().await.is_empty());
    }

    #[tokio::test]
    async fn request_failure_retries_only_the_failed_chunk_and_stops_after_three_attempts() {
        let server = MockServer::start().await;
        let manager = manager_for(&server);
        let ids = enqueue(&manager, &[2_000_000; 3]).await;
        let failing_id = ids[1].clone();
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                if request_ids(request).contains(&failing_id) {
                    ResponseTemplate::new(503)
                } else {
                    accept(request)
                }
            })
            .mount(&server)
            .await;

        for _ in 0..MAX_SEND_ATTEMPTS {
            assert!(manager.flush().await.is_err());
        }
        manager.flush().await.unwrap();
        let requests = server.received_requests().await.unwrap();
        let sent: Vec<_> = requests.iter().flat_map(request_ids).collect();
        assert_eq!(sent, [&ids[..], &ids[1..2], &ids[1..2]].concat());
        assert!(manager.send_attempts.lock().await.is_empty());
    }

    #[tokio::test]
    async fn transport_failure_keeps_retries_ahead_of_events_added_during_flush() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager = LangfuseBatchManager::new(Configuration {
            base_path: format!("http://{}", listener.local_addr().unwrap()),
            ..Default::default()
        });
        let first = enqueue(&manager, &[200]).await;
        let disconnect = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.read_u8().await.unwrap();
            // The server holds the response open until enqueue succeeds.
            let second = tokio::time::timeout(Duration::from_secs(2), enqueue(&manager, &[200]))
                .await
                .unwrap();
            drop(stream);
            second
        };
        let (result, second) = tokio::join!(manager.flush(), disconnect);
        assert!(result.is_err());
        let pending = manager.batch.lock().await;
        let ids: Vec<_> = pending.iter().map(IngestionEvent::id).collect();
        assert_eq!(ids, [first, second].concat());
        assert_eq!(manager.send_attempts.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn drops_events_langfuse_rejects_as_client_errors() {
        let server = langfuse_failing_every_event_with(400).await;
        let manager = manager_for(&server);
        manager.add_event(trace_event()).await;
        manager.add_event(trace_event()).await;

        assert!(manager.send_async().await.is_err());

        assert_eq!(pending_events(&manager).await, 0);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn retries_server_errors_a_bounded_number_of_times() {
        let server = langfuse_failing_every_event_with(500).await;
        let manager = manager_for(&server);
        manager.add_event(trace_event()).await;

        for _ in 0..MAX_SEND_ATTEMPTS + 2 {
            let _ = manager.send_async().await;
        }

        assert_eq!(pending_events(&manager).await, 0);
        assert!(manager.send_attempts.lock().await.is_empty());
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            MAX_SEND_ATTEMPTS as usize
        );
    }

    #[tokio::test]
    async fn pending_batch_stays_bounded_while_langfuse_keeps_failing() {
        let server = langfuse_failing_every_event_with(503).await;
        let manager = manager_for(&server);

        for _ in 0..20 {
            manager.add_event(trace_event()).await;
            let _ = manager.send_async().await;

            // Every event is retained for at most `MAX_SEND_ATTEMPTS - 1` failed flushes
            assert!(pending_events(&manager).await < MAX_SEND_ATTEMPTS as usize);
            assert!(manager.send_attempts.lock().await.len() < MAX_SEND_ATTEMPTS as usize);
        }
    }

    #[tokio::test]
    async fn empty_response_retries_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(207).set_body_json(json!({ "successes": [], "errors": [] })),
            )
            .mount(&server)
            .await;
        let manager = manager_for(&server);
        manager.add_event(trace_event()).await;

        manager.send_async().await.unwrap();

        assert_eq!(pending_events(&manager).await, 0);
    }
}
