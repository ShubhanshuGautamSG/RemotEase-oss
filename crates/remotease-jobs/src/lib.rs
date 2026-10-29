//! Durable, checkpointed, approval-gated job runner.
//!
//! [`Jobs::submit`] persists a `queued` row in the `jobs` table (spec §6) and
//! spawns a tokio task driving the [`remotease_registry::JobHandler`]. Every
//! state transition lands in SQLite before it is broadcast on the job's
//! [`JobEvent`] stream, so `queued`/`running`/`awaiting` rows survive a
//! process crash — though the running task does not. [`Jobs::resume_pending`]
//! is called at boot to move those in-flight rows to `interrupted`, keeping
//! their last checkpoint so the job can be re-submitted and resume.
//!
//! Approval gating: the handler names its gated steps via
//! `JobHandler::destructive_steps`. `job.checkpoint(step)` on one of those
//! parks a `requires_approval` job at `AwaitingApproval` until a human calls
//! [`Jobs::approve`]; any other checkpoint only records progress and the job
//! runs straight through.
//!
//! This crate does not enable `remotease-secrets`' `resolver` feature — it
//! hands handlers a [`SecretStore`] handle but can never see material itself.

mod runner;
mod store;

pub use runner::{JobEvent, Jobs};
pub use store::{JobError, JobId, JobRecord, JobState, JobStore, StepState};
