//! Typed text retrieval orchestration through shared admission and Job state.

use std::{collections::BTreeSet, future::Future, sync::Arc};

use infer_core::{
    AttemptOutcome, AttemptSnapshot, AttemptTrigger, ExecutionMode, ExecutionRequirements,
    JobState, Modality, RequestConstraints, RetrievalEmbeddingItem, RetrievalEmbeddingRequest,
    RetrievalEmbeddingResponse, RetrievalEmbeddingVector, RetrievalProvenance,
    RetrievalRerankRequest, RetrievalRerankResponse,
};
use infer_provider::{
    DynRetrievalExecutor, ProviderError, RetrievalBuildContract, RetrievalEmbeddingExecutionOutput,
    RetrievalEmbeddingKind, RetrievalRerankExecutionOutput,
};
use infer_store::UsageLedgerEntry;
use serde_json::json;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::{
    JobPreparation, PreparedRun, Runtime, RuntimeError, attempt_policy, audit_event,
    execution_origin_for_provider, unix_time_ms,
};

impl Runtime {
    pub async fn execute_retrieval_embedding(
        self: &Arc<Self>,
        app_id: &str,
        request: RetrievalEmbeddingRequest,
        kind: RetrievalEmbeddingKind,
    ) -> Result<RetrievalEmbeddingResponse, RuntimeError> {
        request.validate()?;
        let logical_model = request.model.clone();
        let identities = request
            .inputs
            .iter()
            .map(|input| (input.id.clone(), input.source_revision.clone()))
            .collect::<Vec<_>>();
        let expected_count = identities.len();
        let constraints = request.constraints()?;
        let data_plane = match kind {
            RetrievalEmbeddingKind::Query | RetrievalEmbeddingKind::Documents => "text.embedding",
        };
        let (prepared, (output, space)) = self
            .run_retrieval_job(
                app_id,
                logical_model,
                constraints,
                data_plane,
                move |executor, model, cancellation| async move {
                    let output = executor.embed(&model, request, kind, cancellation).await?;
                    let space = validate_embeddings(&output, expected_count)?;
                    Ok((output, space))
                },
            )
            .await?;
        let data = identities
            .into_iter()
            .zip(output.embeddings)
            .map(|((id, source_revision), values)| RetrievalEmbeddingItem {
                id,
                source_revision,
                embedding: RetrievalEmbeddingVector {
                    values,
                    dimensions: output.dimensions,
                    normalized: output.normalized,
                    distance_metric: "cosine".into(),
                    space: space.clone(),
                },
            })
            .collect();
        Ok(RetrievalEmbeddingResponse {
            id: prepared.job_id.clone(),
            object: data_plane.into(),
            created_at: (unix_time_ms() / 1_000).try_into().unwrap_or_default(),
            status: "completed".into(),
            data,
            provenance: retrieval_provenance(
                &prepared,
                output.provenance,
                output.instruction_revision,
            ),
        })
    }

    pub async fn execute_retrieval_rerank(
        self: &Arc<Self>,
        app_id: &str,
        request: RetrievalRerankRequest,
    ) -> Result<RetrievalRerankResponse, RuntimeError> {
        request.validate()?;
        let logical_model = request.model.clone();
        let query_revision = request.query.source_revision.clone();
        let available_results = request.candidates.len();
        let expected_results = request.top_n.unwrap_or(available_results);
        let constraints = request.constraints()?;
        let (prepared, output) = self
            .run_retrieval_job(
                app_id,
                logical_model,
                constraints,
                "text.rerank",
                move |executor, model, cancellation| async move {
                    let output = executor.rerank(&model, request, cancellation).await?;
                    validate_rerank(&output, expected_results, available_results)?;
                    Ok(output)
                },
            )
            .await?;
        let RetrievalRerankExecutionOutput {
            mut results,
            instruction_revision,
            score_semantics,
            provenance,
        } = output;
        results.truncate(expected_results);
        Ok(RetrievalRerankResponse {
            id: prepared.job_id.clone(),
            object: "text.rerank".into(),
            created_at: (unix_time_ms() / 1_000).try_into().unwrap_or_default(),
            status: "completed".into(),
            query_revision,
            results,
            score_semantics,
            provenance: retrieval_provenance(&prepared, provenance, Some(instruction_revision)),
        })
    }

    async fn run_retrieval_job<T, Execution>(
        self: &Arc<Self>,
        app_id: &str,
        logical_model: String,
        constraints: RequestConstraints,
        data_plane: &'static str,
        execute: impl FnOnce(DynRetrievalExecutor, String, CancellationToken) -> Execution
        + Send
        + 'static,
    ) -> Result<(PreparedRun, T), RuntimeError>
    where
        T: Send + 'static,
        Execution: Future<Output = Result<T, ProviderError>> + Send,
    {
        // Preparation can persist a Job before registering it in memory. Keep that
        // work and every subsequent transition owned by a task independent of the waiter.
        let disconnected = CancellationToken::new();
        let _cancel_on_drop = disconnected.clone().drop_guard();
        let runtime = Arc::clone(self);
        let app_id = app_id.to_owned();
        tokio::spawn(async move {
            if disconnected.is_cancelled() {
                return Err(RuntimeError::Cancelled);
            }
            let prepared = runtime
                .prepare_retrieval_job(&app_id, &logical_model, constraints, data_plane)
                .await?;
            let output = {
                let run = async {
                    let result = async {
                        check_retrieval_interruption(&prepared)?;
                        let executor = runtime.retrieval_executor(&prepared.provider_id)?;
                        let _reservation = runtime.reserve_resource(&prepared).await?;
                        let _permit = runtime.acquire(&prepared).await?;
                        runtime.begin_retrieval_attempt(&prepared).await?;
                        check_retrieval_interruption(&prepared)?;
                        let output = runtime
                            .await_vision(
                                &prepared,
                                execute(
                                    executor,
                                    prepared.physical_model.clone(),
                                    prepared.cancellation.clone(),
                                ),
                            )
                            .await?;
                        runtime.complete_retrieval_success(&prepared).await?;
                        Ok(output)
                    }
                    .await;
                    match result {
                        Ok(output) => Ok(output),
                        Err(error) => {
                            Err(runtime.complete_retrieval_error(&prepared, error).await?)
                        }
                    }
                };
                tokio::pin!(run);
                tokio::select! {
                    biased;
                    _ = disconnected.cancelled() => {
                        prepared.cancellation.cancel();
                        // Settle immediately and keep polling admission or provider cleanup.
                        let (cancelled, output) = tokio::join!(
                            biased;
                            runtime.cancel(&prepared.job_id),
                            &mut run,
                        );
                        cancelled?;
                        output?
                    }
                    output = &mut run => output?,
                }
            };
            Ok((prepared, output))
        })
        .await
        .map_err(|_| ProviderError::Protocol("retrieval task owner failed".into()))?
    }

    async fn begin_retrieval_attempt(&self, prepared: &PreparedRun) -> Result<(), RuntimeError> {
        // Serialize opening the Attempt and its reservation with explicit Job cancellation.
        let mut jobs = self.jobs.lock().await;
        let entry = jobs
            .get_mut(&prepared.job_id)
            .expect("prepared retrieval Job must remain registered");
        check_retrieval_interruption(prepared)?;
        entry.snapshot.state = JobState::Running;
        self.persist_snapshot(
            &entry.snapshot,
            audit_event("job.state_changed", json!({ "state": "running" })),
        )?;
        entry.snapshot.attempts.push(AttemptSnapshot {
            number: 1,
            provider: prepared.provider_id.clone(),
            deployment: prepared.deployment_id.clone(),
            outcome: AttemptOutcome::Running,
            trigger: AttemptTrigger::Initial,
            error_kind: None,
            error: None,
        });
        self.persist_snapshot(
            &entry.snapshot,
            audit_event(
                "attempt.opened",
                json!({
                    "number": 1,
                    "trigger": "initial",
                    "provider": prepared.provider_id,
                    "deployment": prepared.deployment_id,
                }),
            ),
        )?;
        self.reserve_attempt(prepared, 1)
    }

    async fn complete_retrieval_success(&self, prepared: &PreparedRun) -> Result<(), RuntimeError> {
        let mut jobs = self.jobs.lock().await;
        let entry = jobs
            .get_mut(&prepared.job_id)
            .expect("prepared retrieval Job must remain registered");
        check_retrieval_interruption(prepared)?;
        let mut snapshot = entry.snapshot.clone();
        snapshot.state = JobState::Succeeded;
        snapshot.attempts[0].outcome = AttemptOutcome::Succeeded;
        if let Some(store) = &self.store {
            store.persist_job_and_settle_with_event(
                &snapshot,
                UsageLedgerEntry {
                    job_id: prepared.job_id.clone(),
                    attempt_number: 1,
                    app_id: prepared.app_id.clone(),
                    provider: prepared.provider_id.clone(),
                    deployment: prepared.deployment_id.clone(),
                    execution_origin: execution_origin_for_provider(
                        &self.config,
                        &prepared.provider_id,
                    ),
                    outcome: "succeeded".into(),
                    amount_usd: prepared.estimated_cost_usd,
                    estimated: true,
                    input_tokens: None,
                    output_tokens: None,
                    total_tokens: None,
                },
                audit_event(
                    "attempt.finished",
                    json!({ "number": 1, "outcome": "succeeded", "error_kind": null }),
                ),
            )?;
        }
        entry.snapshot = snapshot;
        entry.admission_permit.take();
        entry.cancellation.cancel();
        self.health.record_success(&prepared.provider_id);
        self.metrics.succeeded();
        self.persist_snapshot(
            &entry.snapshot,
            audit_event("job.state_changed", json!({ "state": "succeeded" })),
        )
    }

    async fn complete_retrieval_error(
        &self,
        prepared: &PreparedRun,
        error: RuntimeError,
    ) -> Result<RuntimeError, RuntimeError> {
        // Admission and explicit cancellation may already have finished this Job.
        let state = self.jobs.lock().await[&prepared.job_id].snapshot.state;
        match state {
            JobState::Cancelled => return Ok(RuntimeError::Cancelled),
            JobState::Expired => return Ok(RuntimeError::DeadlineExpired),
            JobState::Failed | JobState::Succeeded => return Ok(error),
            JobState::Queued | JobState::Running => {}
        }
        let error = match error {
            RuntimeError::Cancelled | RuntimeError::DeadlineExpired => error,
            // A worker can report an error before await_vision observes its cancellation.
            _ => check_retrieval_interruption(prepared)
                .err()
                .unwrap_or(error),
        };
        let (error_kind, message) = match &error {
            RuntimeError::Cancelled => {
                self.cancel(&prepared.job_id).await?;
                return Ok(self.terminal_error_for(&prepared.job_id).await);
            }
            RuntimeError::DeadlineExpired => {
                if self.expire_active_job(&prepared.job_id).await? {
                    self.metrics.expired();
                }
                return Ok(self.terminal_error_for(&prepared.job_id).await);
            }
            RuntimeError::Provider(provider) => (
                attempt_policy::kind_code(provider.kind()),
                provider.public_message().to_owned(),
            ),
            RuntimeError::QuotaExceeded { .. } => (
                "quota_rejected",
                "quota reservation was rejected".to_owned(),
            ),
            _ => ("execution_failed", error.public_message()),
        };
        if !self
            .terminalize_active_job(
                None,
                &prepared.job_id,
                JobState::Failed,
                error_kind,
                &message,
                Some(message.clone()),
            )
            .await?
        {
            return Ok(self.terminal_error_for(&prepared.job_id).await);
        }
        if let RuntimeError::Provider(provider) = &error {
            self.health.record_failure(&prepared.provider_id, provider);
        }
        self.metrics.failed();
        Ok(error)
    }

    async fn prepare_retrieval_job(
        &self,
        app_id: &str,
        logical_model: &str,
        constraints: RequestConstraints,
        expected_data_plane: &'static str,
    ) -> Result<PreparedRun, RuntimeError> {
        self.prepare_job(
            app_id,
            JobPreparation {
                logical_model,
                constraints,
                execution_requirements: ExecutionRequirements {
                    input_modalities: BTreeSet::from([Modality::Text]),
                    execution_mode: ExecutionMode::Unary,
                    ..ExecutionRequirements::default()
                },
                reasoning_effort: None,
                estimated_tokens: 0,
                id_prefix: "semantic",
                expected_data_plane,
                capability_contract: super::current_admitted_capability_contract(
                    match expected_data_plane {
                        "text.embedding" => "infer.text.embedding@20260812.1",
                        "text.rerank" => "infer.text.rerank@20260812.1",
                        _ => unreachable!("validated retrieval data plane"),
                    },
                ),
                durable_payload: None,
            },
        )
        .await
    }

    fn retrieval_executor(&self, id: &str) -> Result<DynRetrievalExecutor, RuntimeError> {
        self.retrieval_executors
            .get(id)
            .cloned()
            .ok_or_else(|| RuntimeError::ProviderUnavailable(id.to_owned()))
    }
}

fn check_retrieval_interruption(prepared: &PreparedRun) -> Result<(), RuntimeError> {
    if prepared.cancellation.is_cancelled() {
        Err(RuntimeError::Cancelled)
    } else if prepared
        .deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        Err(RuntimeError::DeadlineExpired)
    } else {
        Ok(())
    }
}

fn validate_embeddings(
    output: &RetrievalEmbeddingExecutionOutput,
    expected_count: usize,
) -> Result<String, ProviderError> {
    if !output.normalized
        || output.dimensions == 0
        || output.provenance.embedding_dimensions != Some(output.dimensions)
        || output.embeddings.len() != expected_count
        || output.embeddings.iter().any(|embedding| {
            embedding.len() != output.dimensions
                || embedding.iter().any(|value| !value.is_finite())
                || !unit_norm_within_tolerance(embedding)
        })
    {
        return Err(ProviderError::Protocol(
            "retrieval worker returned an invalid embedding tensor".into(),
        ));
    }
    output
        .provenance
        .embedding_space
        .clone()
        .ok_or_else(|| ProviderError::Protocol("embedding Build omitted its space identity".into()))
}

fn unit_norm_within_tolerance(embedding: &[f32]) -> bool {
    let squared_norm = embedding
        .iter()
        .map(|value| f64::from(*value) * f64::from(*value))
        .sum::<f64>();
    (squared_norm.sqrt() - 1.0).abs() <= 1e-3
}

fn validate_rerank(
    output: &RetrievalRerankExecutionOutput,
    expected_results: usize,
    available_results: usize,
) -> Result<(), ProviderError> {
    let mut identities = BTreeSet::new();
    let valid = output.results.len() >= expected_results
        && output.results.len() <= available_results
        && output.results.iter().enumerate().all(|(index, result)| {
            identities.insert(result.candidate_id.as_str())
                && result.rank == index + 1
                && result.score.is_finite()
                && (0.0..=1.0).contains(&result.score)
                && (index == 0 || output.results[index - 1].score >= result.score)
        });
    if !valid {
        return Err(ProviderError::Protocol(
            "retrieval worker returned an invalid ranking".into(),
        ));
    }
    Ok(())
}

fn retrieval_provenance(
    prepared: &super::PreparedRun,
    provenance: RetrievalBuildContract,
    instruction_revision: Option<String>,
) -> RetrievalProvenance {
    RetrievalProvenance {
        job_id: prepared.job_id.clone(),
        provider: prepared.provider_id.clone(),
        deployment: prepared.deployment_id.clone(),
        model_build: provenance.model_build,
        model_revision: provenance.model_revision,
        artifact_sha256: provenance.artifact_sha256,
        tokenizer_identity: provenance.tokenizer_identity,
        instruction_revision,
        runtime: provenance.runtime,
        precision: provenance.precision,
        embedding_space: provenance.embedding_space,
    }
}

#[cfg(test)]
#[path = "retrieval_execution_tests.rs"]
mod tests;
