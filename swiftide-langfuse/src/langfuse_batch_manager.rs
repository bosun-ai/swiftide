use crate::apis::Error;
use crate::apis::configuration::Configuration;
use crate::apis::ingestion_api::ingestion_batch;
use crate::models::{IngestionBatchRequest, IngestionEvent};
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

// https://github.com/langfuse/langfuse/blob/v3.227.3/fern/apis/server/definition/ingestion.yml#L27
const MAX_BATCH_BYTES: usize = 3_500_000;
const EMPTY_BATCH_BYTES: usize = br#"{"batch":[]}"#.len();

/// Measure the same JSON reqwest sends without allocating a second copy of the input.
#[derive(Default)]
struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct FlushOutcome {
    retries: Vec<IngestionEvent>,
    succeeded: bool,
    failed: bool,
    request_error: Option<anyhow::Error>,
}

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
        let events = std::mem::take(&mut *self.batch.lock().await);
        let mut outcome = FlushOutcome::default();
        let mut batch = Vec::new();
        let mut bytes = EMPTY_BATCH_BYTES;

        for event in events {
            let mut size = ByteCount::default();
            if serde_json::to_writer(&mut size, &event).is_err()
                || EMPTY_BATCH_BYTES + size.0 > MAX_BATCH_BYTES
            {
                tracing::warn!(
                    bytes = size.0,
                    "Dropping unserializable or oversized Langfuse event"
                );
                self.send_attempts.lock().await.remove(event.id());
                outcome.failed = true;
                continue;
            }

            // A comma separates consecutive events, but never precedes the first.
            if !batch.is_empty() && bytes + 1 + size.0 > MAX_BATCH_BYTES {
                self.send_batch(std::mem::take(&mut batch), &mut outcome)
                    .await;
                bytes = EMPTY_BATCH_BYTES;
            }
            bytes += usize::from(!batch.is_empty()) + size.0;
            batch.push(event);
        }
        if !batch.is_empty() {
            self.send_batch(batch, &mut outcome).await;
        }

        if !outcome.retries.is_empty() {
            tracing::warn!(
                count = outcome.retries.len(),
                "Retrying failed Langfuse events"
            );
            self.batch.lock().await.splice(0..0, outcome.retries);
        }
        if let Some(error) = outcome.request_error {
            return Err(error);
        }
        if outcome.failed && !outcome.succeeded {
            anyhow::bail!("Langfuse ingestion failed for all items");
        }
        Ok(())
    }

    pub async fn add_event(&self, event: IngestionEvent) {
        self.batch.lock().await.push(event);
    }

    async fn send_batch(&self, batch: Vec<IngestionEvent>, outcome: &mut FlushOutcome) {
        let mut payload = IngestionBatchRequest {
            batch,
            metadata: None,
        };
        let mut remaining = Vec::new();
        loop {
            match ingestion_batch(&self.config, &payload).await {
                Ok(response) => {
                    outcome.succeeded |= !response.successes.is_empty();
                    outcome.failed |= !response.errors.is_empty();
                    let retryable: HashSet<_> = response
                        .errors
                        .iter()
                        .filter(|error| is_retryable(error.status))
                        .map(|error| error.id.as_str())
                        .collect();
                    if !response.errors.is_empty() {
                        tracing::warn!(
                            failed = response.errors.len(),
                            retryable = retryable.len(),
                            "Langfuse rejected events"
                        );
                    }
                    self.collect_retries(payload.batch, &mut outcome.retries, |id| {
                        retryable.contains(id)
                    })
                    .await;
                }
                Err(Error::ResponseError(response))
                    if response.status == reqwest::StatusCode::PAYLOAD_TOO_LARGE =>
                {
                    // A proxy can enforce a smaller limit. Only split a rejected request,
                    // processing the left half first to preserve event order.
                    if payload.batch.len() > 1 {
                        remaining.push(payload.batch.split_off(payload.batch.len() / 2));
                        continue;
                    }
                    tracing::warn!(status = 413, "Dropping oversized Langfuse event");
                    self.send_attempts
                        .lock()
                        .await
                        .remove(payload.batch[0].id());
                    outcome.failed = true;
                }
                Err(error) => {
                    let (status, retryable) = match error {
                        Error::ResponseError(response) => {
                            let status = response.status.as_u16();
                            (Some(status), is_retryable(status.into()))
                        }
                        Error::Reqwest(e) => (None, !e.is_builder()),
                        Error::Io(_) => (None, true),
                        Error::Serde(_) => (None, false),
                    };
                    tracing::warn!(
                        status,
                        retryable,
                        count = payload.batch.len(),
                        "Langfuse request failed"
                    );
                    outcome.request_error.get_or_insert_with(|| match status {
                        Some(status) => {
                            anyhow::anyhow!("Langfuse ingestion returned HTTP {status}")
                        }
                        None => anyhow::anyhow!("Langfuse ingestion request failed"),
                    });
                    self.collect_retries(payload.batch, &mut outcome.retries, |_| retryable)
                        .await;
                }
            }
            let Some(next) = remaining.pop() else { break };
            payload.batch = next;
        }
    }

    /// Keep the original event IDs so Langfuse can deduplicate retries after a lost response.
    async fn collect_retries(
        &self,
        sent: Vec<IngestionEvent>,
        retries: &mut Vec<IngestionEvent>,
        should_retry: impl Fn(&str) -> bool,
    ) {
        let mut exhausted = 0;
        let mut attempts = self.send_attempts.lock().await;
        for event in sent {
            let id = event.id();
            if !should_retry(id) {
                attempts.remove(id);
                continue;
            }
            let count = attempts.entry(id.to_owned()).or_insert(0);
            *count += 1;
            if *count < MAX_SEND_ATTEMPTS {
                retries.push(event);
            } else {
                attempts.remove(id);
                exhausted += 1;
            }
        }
        if exhausted > 0 {
            tracing::warn!(exhausted, "Dropping Langfuse events after retry limit");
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
    async fn retries_only_transient_items_in_a_partial_response() {
        let server = MockServer::start().await;
        let manager = manager_for(&server);
        let ids = enqueue(&manager, &[200; 4]).await;
        let response = json!({
            "successes": [{"id": ids[0], "status": 201}],
            "errors": [
                {"id": ids[1], "status": 429},
                {"id": ids[2], "status": 400},
                {"id": ids[3], "status": 503}
            ]
        });
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(207).set_body_json(response))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(accept)
            .mount(&server)
            .await;

        manager.flush().await.unwrap();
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
        assert_eq!(manager.send_attempts.lock().await.len(), 1);

        let server = MockServer::builder()
            .listener(listener.into_std().unwrap())
            .start()
            .await;
        Mock::given(method("POST"))
            .respond_with(accept)
            .mount(&server)
            .await;
        manager.flush().await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(request_ids(&requests[0]), [first, second].concat());
        assert_eq!(pending_events(&manager).await, 0);
        assert!(manager.send_attempts.lock().await.is_empty());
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
