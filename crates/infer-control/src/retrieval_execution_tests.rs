use super::*;
use infer_auth::AppCredentials;
use infer_core::{JobSnapshot, Priority, RuntimeConfig};
use infer_provider::{ProviderFailureKind, RetrievalExecutor};
use infer_store::{ConfigSnapshot, Store};
use std::{collections::BTreeMap, time::Duration};
use tokio::{sync::Notify, time::timeout};

const APP: &str = "local-operator";
const PROVIDER: &str = "qwen3-retrieval-local";
const WAIT: Duration = Duration::from_secs(4);

#[derive(Default)]
struct BlockingWorker {
    started: Notify,
    cancelled: Notify,
    release: Notify,
}

impl BlockingWorker {
    async fn block<T>(&self, cancellation: CancellationToken) -> Result<T, ProviderError> {
        self.started.notify_one();
        cancellation.cancelled().await;
        self.cancelled.notify_one();
        self.release.notified().await;
        Err(ProviderError::Classified {
            kind: ProviderFailureKind::Unavailable,
            message: "worker stopped".into(),
        })
    }
}

#[async_trait::async_trait]
impl RetrievalExecutor for BlockingWorker {
    fn id(&self) -> &str {
        PROVIDER
    }

    async fn embed(
        &self,
        _model: &str,
        _request: RetrievalEmbeddingRequest,
        _kind: RetrievalEmbeddingKind,
        cancellation: CancellationToken,
    ) -> Result<RetrievalEmbeddingExecutionOutput, ProviderError> {
        self.block(cancellation).await
    }

    async fn rerank(
        &self,
        _model: &str,
        _request: RetrievalRerankRequest,
        cancellation: CancellationToken,
    ) -> Result<RetrievalRerankExecutionOutput, ProviderError> {
        self.block(cancellation).await
    }
}

fn fixture(worker: Option<DynRetrievalExecutor>) -> (Arc<Runtime>, Arc<Store>) {
    let mut config: RuntimeConfig =
        toml::from_str(include_str!("../../../config/infer.example.toml")).unwrap();
    config.apps.get_mut(APP).unwrap().max_pending_jobs = 1;
    config.resources.admission_capacity.cpu_slots = Some(1);
    for deployment in config.deployments.values_mut() {
        if deployment.provider == PROVIDER {
            deployment.resource_estimate.cpu_slots = 1;
        }
    }
    let store = Arc::new(
        Store::open_in_memory(ConfigSnapshot::from_serializable(&config).unwrap()).unwrap(),
    );
    let mut runtime = Runtime::with_providers_and_store(
        config,
        BTreeMap::new(),
        Some(store.clone()),
        AppCredentials::empty(),
    );
    if let Some(worker) = worker {
        Arc::get_mut(&mut runtime)
            .unwrap()
            .retrieval_executors
            .insert(worker.id().to_owned(), worker);
    }
    (runtime, store)
}

fn placement_metadata() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("infer.placement".into(), "local_only".into()),
        ("infer.offline_required".into(), "true".into()),
        ("infer.fallback".into(), "none".into()),
    ])
}

fn embedding_request(kind: RetrievalEmbeddingKind) -> RetrievalEmbeddingRequest {
    let model = match kind {
        RetrievalEmbeddingKind::Query => "semantic.embed_query",
        RetrievalEmbeddingKind::Documents => "semantic.embed_documents",
    };
    serde_json::from_value(json!({
        "model": model,
        "metadata": placement_metadata(),
        "inputs": [{"id": "input", "text": "test", "source_revision": "input:1"}],
    }))
    .unwrap()
}

fn rerank_request() -> RetrievalRerankRequest {
    serde_json::from_value(json!({
        "model": "semantic.rerank",
        "metadata": placement_metadata(),
        "query": {"id": "query", "text": "test", "source_revision": "query:1"},
        "candidates": [{"id": "a", "text": "test", "source_revision": "a:1"}],
    }))
    .unwrap()
}

async fn job_id(runtime: &Runtime) -> String {
    runtime.jobs.lock().await.keys().next().unwrap().clone()
}

async fn settled_attempt(
    runtime: &Runtime,
    store: &Store,
    id: &str,
    state: JobState,
    error_kind: &str,
) -> JobSnapshot {
    let job = store.load_job(id).unwrap().unwrap();
    assert_eq!(job.state, state);
    assert_eq!(job.attempts.len(), 1);
    assert_eq!(job.attempts[0].outcome, AttemptOutcome::Failed);
    assert_eq!(job.attempts[0].error_kind.as_deref(), Some(error_kind));
    assert!(store.active_reservations().unwrap().is_empty());
    assert_eq!(store.accounting_summary().unwrap().settled_entries, 1);
    assert_eq!(
        store
            .audit_events(id)
            .unwrap()
            .iter()
            .filter(|event| event.kind == "attempt.finished")
            .count(),
        1
    );
    assert!(runtime.jobs.lock().await[id].admission_permit.is_none());
    job
}

async fn wait_for_worker_release(runtime: &Runtime) {
    timeout(WAIT, async {
        loop {
            let stats = runtime.metrics().await;
            if stats.provider_queues[PROVIDER].active == 0
                && stats.node_capacity.cpu_slots.unwrap().reserved == 0
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn dropping_each_running_retrieval_settles_while_the_worker_cleans_up() {
    for kind in [
        Some(RetrievalEmbeddingKind::Query),
        Some(RetrievalEmbeddingKind::Documents),
        None,
    ] {
        let worker = Arc::new(BlockingWorker::default());
        let (runtime, store) = fixture(Some(worker.clone()));
        let caller = tokio::spawn({
            let runtime = runtime.clone();
            async move {
                match kind {
                    Some(kind) => runtime
                        .execute_retrieval_embedding(APP, embedding_request(kind), kind)
                        .await
                        .map(|_| ()),
                    None => runtime
                        .execute_retrieval_rerank(APP, rerank_request())
                        .await
                        .map(|_| ()),
                }
            }
        });
        timeout(WAIT, worker.started.notified()).await.unwrap();
        let id = job_id(&runtime).await;
        assert_eq!(store.active_reservations().unwrap().len(), 1);

        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        timeout(WAIT, worker.cancelled.notified()).await.unwrap();
        settled_attempt(&runtime, &store, &id, JobState::Cancelled, "cancelled").await;
        assert!(runtime.app_admission.try_admit(APP).is_ok());
        assert_eq!(runtime.metrics().await.provider_queues[PROVIDER].active, 1);

        worker.release.notify_one();
        wait_for_worker_release(&runtime).await;
        let stats = runtime.metrics().await;
        assert_eq!(stats.cancelled, 1);
        assert_eq!(stats.failed, 0);
        assert_eq!(stats.succeeded, 0);
    }
}

#[tokio::test]
async fn dropping_or_explicitly_cancelling_queued_retrieval_removes_the_ticket() {
    let worker = Arc::new(BlockingWorker::default());
    let (runtime, store) = fixture(Some(worker));
    let held_permit = runtime.schedulers[PROVIDER]
        .acquire(
            "held".into(),
            Priority::Normal,
            None,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    let kind = RetrievalEmbeddingKind::Query;
    for explicit in [false, true] {
        let caller = tokio::spawn({
            let runtime = runtime.clone();
            async move {
                runtime
                    .execute_retrieval_embedding(APP, embedding_request(kind), kind)
                    .await
            }
        });
        timeout(WAIT, async {
            while runtime.metrics().await.provider_queues[PROVIDER].pending_normal == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let id = runtime
            .jobs
            .lock()
            .await
            .values()
            .find(|entry| entry.snapshot.state == JobState::Queued)
            .unwrap()
            .snapshot
            .id
            .clone();
        if explicit {
            assert!(runtime.cancel(&id).await.unwrap());
            assert!(matches!(
                caller.await.unwrap(),
                Err(RuntimeError::Cancelled)
            ));
        } else {
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
        }
        timeout(WAIT, async {
            loop {
                let stats = runtime.metrics().await;
                if stats.provider_queues[PROVIDER].pending_normal == 0
                    && stats.node_capacity.cpu_slots.unwrap().reserved == 0
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let job = store.load_job(&id).unwrap().unwrap();
        assert_eq!(job.state, JobState::Cancelled);
        assert!(job.attempts.is_empty());
        assert!(runtime.app_admission.try_admit(APP).is_ok());
    }
    drop(held_permit);
    let stats = runtime.metrics().await;
    assert_eq!(stats.dispatched, 0);
    assert_eq!(stats.cancelled, 2);
    assert_eq!(stats.failed, 0);
    let accounting = store.accounting_summary().unwrap();
    assert_eq!(accounting.active_reservations, 0);
    assert_eq!(accounting.settled_entries, 0);
}

#[tokio::test]
async fn explicit_cancellation_and_deadline_settle_once_with_their_own_outcomes() {
    for deadline in [false, true] {
        let worker = Arc::new(BlockingWorker::default());
        let (runtime, store) = fixture(Some(worker.clone()));
        let mut request = rerank_request();
        if deadline {
            request
                .metadata
                .insert("infer.deadline_ms".into(), "300".into());
        }
        let caller = tokio::spawn({
            let runtime = runtime.clone();
            async move { runtime.execute_retrieval_rerank(APP, request).await }
        });
        timeout(WAIT, worker.started.notified()).await.unwrap();
        let id = job_id(&runtime).await;
        if !deadline {
            assert!(runtime.cancel(&id).await.unwrap());
        }
        timeout(WAIT, worker.cancelled.notified()).await.unwrap();
        worker.release.notify_one();
        let result = timeout(WAIT, caller).await.unwrap().unwrap();
        if deadline {
            assert!(matches!(result, Err(RuntimeError::DeadlineExpired)));
            settled_attempt(
                &runtime,
                &store,
                &id,
                JobState::Expired,
                "deadline_exceeded",
            )
            .await;
        } else {
            assert!(matches!(result, Err(RuntimeError::Cancelled)));
            settled_attempt(&runtime, &store, &id, JobState::Cancelled, "cancelled").await;
        }
        wait_for_worker_release(&runtime).await;
        let stats = runtime.metrics().await;
        assert_eq!(stats.expired, u64::from(deadline));
        assert_eq!(stats.cancelled, u64::from(!deadline));
        assert_eq!(stats.failed, 0);
    }
}

#[tokio::test]
async fn a_missing_executor_fails_the_job_without_creating_an_attempt() {
    let (runtime, store) = fixture(None);
    let kind = RetrievalEmbeddingKind::Query;
    assert!(matches!(
        runtime
            .execute_retrieval_embedding(APP, embedding_request(kind), kind)
            .await,
        Err(RuntimeError::ProviderUnavailable(provider)) if provider == PROVIDER
    ));
    let job = store.load_job(&job_id(&runtime).await).unwrap().unwrap();
    assert_eq!(job.state, JobState::Failed);
    assert!(job.attempts.is_empty());
    assert!(runtime.app_admission.try_admit(APP).is_ok());
    let accounting = store.accounting_summary().unwrap();
    assert_eq!(accounting.active_reservations, 0);
    assert_eq!(accounting.settled_entries, 0);
    let stats = runtime.metrics().await;
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.dispatched, 0);
}

#[tokio::test]
async fn missing_embedding_space_fails_and_settles_the_attempt() {
    struct MissingEmbeddingSpace;

    #[async_trait::async_trait]
    impl RetrievalExecutor for MissingEmbeddingSpace {
        fn id(&self) -> &str {
            PROVIDER
        }

        async fn embed(
            &self,
            _model: &str,
            _request: RetrievalEmbeddingRequest,
            _kind: RetrievalEmbeddingKind,
            _cancellation: CancellationToken,
        ) -> Result<RetrievalEmbeddingExecutionOutput, ProviderError> {
            Ok(RetrievalEmbeddingExecutionOutput {
                embeddings: vec![vec![1.0]],
                dimensions: 1,
                normalized: true,
                instruction_revision: None,
                provenance: RetrievalBuildContract {
                    model_path: "test-path".into(),
                    model_build: "test-build".into(),
                    model_revision: "test-revision".into(),
                    artifact_sha256: "test-digest".into(),
                    tokenizer_identity: "test-tokenizer".into(),
                    runtime: "test-runtime".into(),
                    precision: "fp32".into(),
                    embedding_space: None,
                    embedding_dimensions: Some(1),
                },
            })
        }

        async fn rerank(
            &self,
            _model: &str,
            _request: RetrievalRerankRequest,
            _cancellation: CancellationToken,
        ) -> Result<RetrievalRerankExecutionOutput, ProviderError> {
            unreachable!()
        }
    }

    let (runtime, store) = fixture(Some(Arc::new(MissingEmbeddingSpace)));
    let kind = RetrievalEmbeddingKind::Query;
    assert!(matches!(
        runtime
            .execute_retrieval_embedding(APP, embedding_request(kind), kind)
            .await,
        Err(RuntimeError::Provider(ProviderError::Protocol(_)))
    ));
    settled_attempt(
        &runtime,
        &store,
        &job_id(&runtime).await,
        JobState::Failed,
        "protocol",
    )
    .await;
    let stats = runtime.metrics().await;
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.succeeded, 0);
}
