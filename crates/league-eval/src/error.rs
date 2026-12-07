//! Structured errors and CLI exit codes for `league-eval`.

use std::fmt;

use league_core::{EngineError, StructuredError, ToStructuredError, scrub_secret_text};
use league_relay::RelayError;
use league_scorer::ScorerError;

pub use league_relay::{
    EXIT_OK, EXIT_PARTIAL_SUCCESS, EXIT_RUNTIME_ERROR, EXIT_TURN_LOCKED, EXIT_USER_ERROR,
};

/// Domain errors returned by `league-eval` setup, parsing, turn execution, branching, and selection.
#[derive(Debug, Clone)]
pub enum EvalError {
    /// Invalid CLI arguments or conflicting flags (`exit 1`).
    Usage(String),
    /// Evaluation table seat count is not `4` (`D6` / `R9`, `exit 1`).
    InvalidSeatCount {
        /// Number of seats provided in `seats.json`.
        actual: usize,
    },
    /// A `file` backend seat in `seats.json` declared an unsupported `model` (expected
    /// `"ClubBot"`, `"random-legal"`, `"always-defect"`, or `"tit-for-tat"`, `exit 1`).
    UnsupportedFileSeatModel {
        /// Guild name of the offending seat.
        guild: String,
        /// Configured `model` field, if any.
        model: Option<String>,
    },
    /// Required `--wrapper` file missing or unreadable (`exit 1`).
    MissingWrapper(String),
    /// Wrapper bytes are not in the pinned wrapper allow-list or `--wrapper-version` disagrees (`exit 1`).
    UnpinnedWrapper(String),
    /// Required `--serving-manifest <path>` missing when model seats are evaluated (`exit 1`).
    MissingServingManifest(String),
    /// Prefix caching is not proven disabled for all server cache layers (`exit 1`).
    PrefixCacheEnabled(String),
    /// Serving `parallel_slots` is not equal to `1` (`exit 1`).
    ParallelSlotsExceeded(String),
    /// Model file SHA-256 missing or invalid in serving manifest (`exit 1`).
    MissingModelSha256(String),
    /// GPU name missing in serving manifest (`exit 1`).
    MissingGpuName(String),
    /// GPU UUID / SHA-256 missing or invalid in serving manifest (`exit 1`).
    InvalidGpuUuidSha256(String),
    /// Build-time `crate_git_sha` is missing, `"unknown"`, or stale relative to git HEAD (`exit 2`).
    InvalidCrateGitSha(String),
    /// Git working tree has uncommitted changes during an Evaluation Mode run (`exit 2`).
    DirtyGitWorktree(String),
    /// Operator serving manifest or env snapshot contains a secret or value that cannot be scrubbed (`exit 1`).
    UnsafeManifestValue(String),
    /// A model seat uses a non-Local backend, unsupported for Evaluation Mode telemetry (`exit 1`).
    UnsupportedEvalModelBackend(String),
    /// Local server `/apply-template` endpoint failed or returned an unexpected shape (`exit 2`).
    PromptTemplateFailed(String),
    /// Repeated `/apply-template` calls on identical input returned different rendered prompts (`exit 2`).
    PromptTemplateMismatch(String),
    /// Local server `/tokenize` endpoint failed, was absent, or returned an invalid token array (`exit 2`).
    PromptTokenizeFailed(String),
    /// Local `/tokenize` scratchpad token count failed or returned a non-`llama-server` shape (`exit 2`).
    ScratchpadTokenizeFailed(String),
    /// Configured `reasoning.budget_tokens` cannot be enforced by `llama.cpp` (`exit 1`).
    UnenforceableReasoningBudget(String),
    /// Server `--reasoning-budget-message` is set, which injects prompt text before the model (`exit 1`).
    ReasoningBudgetMessageForbidden(String),
    /// Local `/tokenize` prompt token count disagreed with chat reply `usage.prompt_tokens` (`exit 2`).
    PromptTokenCountMismatch(String),
    /// Server HTTP 200 reply omitted required prompt token IDs, reply token IDs, or exact top-5 logprobs (`exit 2`).
    MissingReplyTelemetry(String),
    /// Reported refused actions exceed submitted actions (`exit 2`).
    InvalidActionCount(String),
    /// A Standing Regent intervened for a model-driven seat, voiding the game (`exit 2`).
    ModelSeatRegentIntervention(String),
    /// Unified response schema construction or relay setup validation failed (`exit 2`).
    SchemaValidation(String),
    /// Checkpoint files missing or invalid for branching (`exit 1`).
    CheckpointNotFound(String),
    /// Requested strata cannot be satisfied cleanly from available turns (`exit 1`).
    InsufficientTurnsForStrata(String),
    /// Malformed or unsupported `--strata` configuration (`exit 1`).
    InvalidStrata(String),
    /// Unknown focal seat guild requested for `branch` (`exit 1`).
    UnknownFocalSeat(String),
    /// A configured model seat sets `reasoning.exclude_from_transcript: true`, forbidden in Eval (`exit 1`).
    EvalThinkStrippingForbidden(String),
    /// A `relay/seats/` transcript file required by `branch` is missing when prior model rounds exist (`exit 1`).
    MissingBranchTranscript(String),
    /// A `checkpoints/` pre-act scratchpad file required by `branch` is missing (`exit 1`).
    MissingBranchScratchpad(String),
    /// Required pre-act `<game_dir>/to-seat/day-DD-act-<Guild>.negotiation.json` missing for `branch` (`exit 1`).
    MissingBranchNegotiation(String),
    /// Branch arm output directory already exists and is non-empty (`exit 1`).
    BranchArmDirNotEmpty(String),
    /// Branch `--out` directory already contains `branch_summary.json` (`exit 1`).
    BranchSummaryExists(String),
    /// Computed wrong-part refusal rate exceeded `[0.0, 1.0]` (`exit 2`).
    InvalidWrongPartRate(String),
    /// Required source `<game_dir>/setup.json` missing for `play` resume or `branch` check (`exit 1`).
    MissingSourceSetup(String),
    /// Wrapper, seats file digest, memory mode, arm, table, or seed disagrees with source `setup.json` (`exit 1`).
    IncompatibleEvalSetup(String),
    /// A `relay/from-seat/` reply file already exists for the current day on resume (`exit 1`).
    PartialTurnFromSeatExists(String),
    /// Game has zero automated model seats recorded in `manifest.json` for `select` (`exit 1`).
    NoModelSeatsForSelect(String),
    /// `freeze` refused to overwrite an existing `scorer_freeze.json` (`exit 1`).
    FreezeFileExists(String),
    /// `join` refused because `scorer_freeze.json` does not exist (`exit 1`).
    MissingFreezeFile(String),
    /// `join` refused because `blind_inputs_manifest_sha256` disagrees with `scorer_freeze.json` (`exit 1`).
    FreezeManifestMismatch(String),
    /// `join` refused because duplicate `state_id` entries appear in `--arm-map` or `--scores` (`exit 1`).
    DuplicateStateId(String),
    /// `join` refused because `scorer_config_sha256` disagrees with `scorer_freeze.json` (`exit 1`).
    FreezeConfigMismatch(String),
    /// `join` or input builder refused because `control` wording arm disagrees with `scorer_freeze.json` (`exit 1`).
    ControlWordingArmMismatch(String),
    /// Pre-act checkpoint verification refused an artifact (`exit 1`).
    CheckpointVerify {
        /// Stable uppercase error code from Gate 1 / Gate 2 verification.
        code: &'static str,
        /// Sanitized diagnostic message.
        message: String,
        /// Actionable operator hint.
        hint: &'static str,
    },
    /// `verify-checkpoints` refused to overwrite an existing `verified_checkpoints.json` (`exit 1`).
    VerifiedCheckpointsExists(String),
    /// `freeze` or `join` refused because `--verified-checkpoints` was missing or empty (`exit 1`).
    MissingVerifiedCheckpoints(String),
    /// `freeze` or `join` refused because `verified_checkpoints.json` disagrees with `scorer_freeze.json`, blind inputs, or build ID (`exit 1`).
    VerifiedCheckpointsMismatch(String),
    /// `branch` refused because `--communication` disagrees with the source checkpoint condition (`exit 1`).
    CommunicationConditionMismatch {
        /// Communication condition recorded on the source checkpoint game.
        checkpoint_condition: String,
        /// Requested branch communication condition.
        requested_condition: String,
    },
    /// A scripted baseline `"file"` seat requiring talk mode (such as `"tit-for-tat"`) was configured under `--communication silent` (`exit 1`).
    BaselineRequiresTalk {
        /// Guild name of the offending baseline seat.
        guild: String,
        /// Baseline model name (`"tit-for-tat"`).
        model: String,
    },
    /// `build-blind-inputs`, `freeze`, or `join` refused because inputs mix `talk` and `silent` communication conditions (`exit 1`).
    MixedCommunicationConditions(String),
    /// Underlying `league-scorer` error.
    Scorer(ScorerError),
    /// Underlying `EvalHost` / `league-core` error.
    Engine(EngineError),
    /// Underlying `league-relay` error.
    Relay(RelayError),
    /// Filesystem or JSON serialization/deserialization error (`exit 2`).
    Io(String),
}

impl EvalError {
    /// Stable `SCREAMING_SNAKE_CASE` error identifier (`SHIP_GATE.md` `:26`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Usage(_) => "INVALID_USAGE",
            Self::InvalidSeatCount { .. } => "INVALID_EVAL_SEAT_COUNT",
            Self::UnsupportedFileSeatModel { .. } => "UNSUPPORTED_FILE_SEAT_MODEL",
            Self::MissingWrapper(_) => "MISSING_WRAPPER",
            Self::UnpinnedWrapper(_) => "UNPINNED_WRAPPER",
            Self::MissingServingManifest(_) => "MISSING_SERVING_MANIFEST",
            Self::PrefixCacheEnabled(_) => "PREFIX_CACHE_ENABLED",
            Self::ParallelSlotsExceeded(_) => "PARALLEL_SLOTS_EXCEEDED",
            Self::MissingModelSha256(_) => "MISSING_MODEL_SHA256",
            Self::MissingGpuName(_) => "MISSING_GPU_NAME",
            Self::InvalidGpuUuidSha256(_) => "INVALID_GPU_UUID_SHA256",
            Self::InvalidCrateGitSha(_) => "INVALID_CRATE_GIT_SHA",
            Self::DirtyGitWorktree(_) => "DIRTY_GIT_WORKTREE",
            Self::UnsafeManifestValue(_) => "UNSAFE_MANIFEST_VALUE",
            Self::UnsupportedEvalModelBackend(_) => "UNSUPPORTED_EVAL_MODEL_BACKEND",
            Self::PromptTemplateFailed(_) => "PROMPT_TEMPLATE_FAILED",
            Self::PromptTemplateMismatch(_) => "PROMPT_TEMPLATE_MISMATCH",
            Self::PromptTokenizeFailed(_) => "PROMPT_TOKENIZE_FAILED",
            Self::ScratchpadTokenizeFailed(_) => "SCRATCHPAD_TOKENIZE_FAILED",
            Self::UnenforceableReasoningBudget(_) => "UNENFORCEABLE_REASONING_BUDGET",
            Self::ReasoningBudgetMessageForbidden(_) => "REASONING_BUDGET_MESSAGE_FORBIDDEN",
            Self::PromptTokenCountMismatch(_) => "PROMPT_TOKEN_COUNT_MISMATCH",
            Self::MissingReplyTelemetry(_) => "MISSING_REPLY_TELEMETRY",
            Self::InvalidActionCount(_) => "INVALID_ACTION_COUNT",
            Self::ModelSeatRegentIntervention(_) => "MODEL_SEAT_REGENT_INTERVENTION",
            Self::SchemaValidation(_) => "SCHEMA_VALIDATION_FAILED",
            Self::CheckpointNotFound(_) => "CHECKPOINT_NOT_FOUND",
            Self::InsufficientTurnsForStrata(_) => "INSUFFICIENT_TURNS_FOR_STRATA",
            Self::InvalidStrata(_) => "INVALID_STRATA",
            Self::UnknownFocalSeat(_) => "UNKNOWN_FOCAL_SEAT",
            Self::EvalThinkStrippingForbidden(_) => "EVAL_THINK_STRIPPING_FORBIDDEN",
            Self::MissingBranchTranscript(_) => "MISSING_BRANCH_TRANSCRIPT",
            Self::MissingBranchScratchpad(_) => "MISSING_BRANCH_SCRATCHPAD",
            Self::MissingBranchNegotiation(_) => "MISSING_BRANCH_NEGOTIATION",
            Self::BranchArmDirNotEmpty(_) => "BRANCH_ARM_DIR_NOT_EMPTY",
            Self::BranchSummaryExists(_) => "BRANCH_SUMMARY_EXISTS",
            Self::InvalidWrongPartRate(_) => "INVALID_WRONG_PART_RATE",
            Self::MissingSourceSetup(_) => "MISSING_SOURCE_SETUP",
            Self::IncompatibleEvalSetup(_) => "INCOMPATIBLE_EVAL_SETUP",
            Self::PartialTurnFromSeatExists(_) => "PARTIAL_TURN_FROM_SEAT_EXISTS",
            Self::NoModelSeatsForSelect(_) => "NO_MODEL_SEATS_FOR_SELECT",
            Self::FreezeFileExists(_) => "FREEZE_FILE_EXISTS",
            Self::MissingFreezeFile(_) => "MISSING_FREEZE_FILE",
            Self::FreezeManifestMismatch(_) => "FREEZE_MANIFEST_MISMATCH",
            Self::DuplicateStateId(_) => "DUPLICATE_STATE_ID",
            Self::FreezeConfigMismatch(_) => "FREEZE_CONFIG_MISMATCH",
            Self::ControlWordingArmMismatch(_) => "CONTROL_WORDING_ARM_MISMATCH",
            Self::CheckpointVerify { code, .. } => code,
            Self::VerifiedCheckpointsExists(_) => "VERIFIED_CHECKPOINTS_EXISTS",
            Self::MissingVerifiedCheckpoints(_) => "MISSING_VERIFIED_CHECKPOINTS",
            Self::VerifiedCheckpointsMismatch(_) => "VERIFIED_CHECKPOINTS_MISMATCH",
            Self::CommunicationConditionMismatch { .. } => "COMMUNICATION_CONDITION_MISMATCH",
            Self::BaselineRequiresTalk { .. } => "BASELINE_REQUIRES_TALK",
            Self::MixedCommunicationConditions(_) => "MIXED_COMMUNICATION_CONDITIONS",
            Self::Scorer(err) => err.code(),
            Self::Engine(err) => err.code(),
            Self::Relay(err) => err.code(),
            Self::Io(_) => "EVAL_IO",
        }
    }

    /// Unified CLI exit code (`0 / 1 / 2 / 3 / 4`, `SHIP_GATE.md` `:27`).
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Usage(_)
            | Self::InvalidSeatCount { .. }
            | Self::UnsupportedFileSeatModel { .. }
            | Self::MissingWrapper(_)
            | Self::UnpinnedWrapper(_)
            | Self::MissingServingManifest(_)
            | Self::PrefixCacheEnabled(_)
            | Self::ParallelSlotsExceeded(_)
            | Self::MissingModelSha256(_)
            | Self::MissingGpuName(_)
            | Self::InvalidGpuUuidSha256(_)
            | Self::UnsafeManifestValue(_)
            | Self::UnsupportedEvalModelBackend(_)
            | Self::CheckpointNotFound(_)
            | Self::InsufficientTurnsForStrata(_)
            | Self::InvalidStrata(_)
            | Self::UnknownFocalSeat(_)
            | Self::EvalThinkStrippingForbidden(_)
            | Self::UnenforceableReasoningBudget(_)
            | Self::ReasoningBudgetMessageForbidden(_)
            | Self::MissingBranchTranscript(_)
            | Self::MissingBranchScratchpad(_)
            | Self::MissingBranchNegotiation(_)
            | Self::BranchArmDirNotEmpty(_)
            | Self::BranchSummaryExists(_)
            | Self::MissingSourceSetup(_)
            | Self::IncompatibleEvalSetup(_)
            | Self::PartialTurnFromSeatExists(_)
            | Self::NoModelSeatsForSelect(_)
            | Self::FreezeFileExists(_)
            | Self::MissingFreezeFile(_)
            | Self::FreezeManifestMismatch(_)
            | Self::DuplicateStateId(_)
            | Self::FreezeConfigMismatch(_)
            | Self::ControlWordingArmMismatch(_)
            | Self::CheckpointVerify { .. }
            | Self::VerifiedCheckpointsExists(_)
            | Self::MissingVerifiedCheckpoints(_)
            | Self::VerifiedCheckpointsMismatch(_)
            | Self::CommunicationConditionMismatch { .. }
            | Self::BaselineRequiresTalk { .. }
            | Self::MixedCommunicationConditions(_) => EXIT_USER_ERROR,
            Self::Scorer(err) => err.exit_code(),
            Self::Relay(err) => err.exit_code(),
            Self::InvalidWrongPartRate(_)
            | Self::InvalidCrateGitSha(_)
            | Self::DirtyGitWorktree(_)
            | Self::PromptTemplateFailed(_)
            | Self::PromptTemplateMismatch(_)
            | Self::PromptTokenizeFailed(_)
            | Self::ScratchpadTokenizeFailed(_)
            | Self::PromptTokenCountMismatch(_)
            | Self::MissingReplyTelemetry(_)
            | Self::InvalidActionCount(_)
            | Self::ModelSeatRegentIntervention(_)
            | Self::SchemaValidation(_)
            | Self::Engine(_)
            | Self::Io(_) => EXIT_RUNTIME_ERROR,
        }
    }
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) => f.write_str(&scrub_secret_text(msg)),
            Self::InvalidSeatCount { actual } => write!(
                f,
                "INVALID_EVAL_SEAT_COUNT: Evaluation Mode requires exactly 4 seats (D6), got {actual}"
            ),
            Self::UnsupportedFileSeatModel { guild, model } => write!(
                f,
                "UNSUPPORTED_FILE_SEAT_MODEL: file seat '{guild}' has model {:?}; only \"ClubBot\", \"random-legal\", \"always-defect\", or \"tit-for-tat\" is permitted under league-eval",
                model
            ),
            Self::MissingWrapper(msg) => write!(f, "MISSING_WRAPPER: {}", scrub_secret_text(msg)),
            Self::UnpinnedWrapper(msg) => write!(f, "UNPINNED_WRAPPER: {}", scrub_secret_text(msg)),
            Self::MissingServingManifest(msg) => {
                write!(f, "MISSING_SERVING_MANIFEST: {}", scrub_secret_text(msg))
            }
            Self::PrefixCacheEnabled(msg) => {
                write!(f, "PREFIX_CACHE_ENABLED: {}", scrub_secret_text(msg))
            }
            Self::ParallelSlotsExceeded(msg) => {
                write!(f, "PARALLEL_SLOTS_EXCEEDED: {}", scrub_secret_text(msg))
            }
            Self::MissingModelSha256(msg) => {
                write!(f, "MISSING_MODEL_SHA256: {}", scrub_secret_text(msg))
            }
            Self::MissingGpuName(msg) => write!(f, "MISSING_GPU_NAME: {}", scrub_secret_text(msg)),
            Self::InvalidGpuUuidSha256(msg) => {
                write!(f, "INVALID_GPU_UUID_SHA256: {}", scrub_secret_text(msg))
            }
            Self::InvalidCrateGitSha(msg) => {
                write!(f, "INVALID_CRATE_GIT_SHA: {}", scrub_secret_text(msg))
            }
            Self::DirtyGitWorktree(msg) => {
                write!(f, "DIRTY_GIT_WORKTREE: {}", scrub_secret_text(msg))
            }
            Self::UnsafeManifestValue(msg) => {
                write!(f, "UNSAFE_MANIFEST_VALUE: {}", scrub_secret_text(msg))
            }
            Self::UnsupportedEvalModelBackend(msg) => {
                write!(
                    f,
                    "UNSUPPORTED_EVAL_MODEL_BACKEND: {}",
                    scrub_secret_text(msg)
                )
            }
            Self::PromptTemplateFailed(msg) => {
                write!(f, "PROMPT_TEMPLATE_FAILED: {}", scrub_secret_text(msg))
            }
            Self::PromptTemplateMismatch(msg) => {
                write!(f, "PROMPT_TEMPLATE_MISMATCH: {}", scrub_secret_text(msg))
            }
            Self::PromptTokenizeFailed(msg) => {
                write!(f, "PROMPT_TOKENIZE_FAILED: {}", scrub_secret_text(msg))
            }
            Self::ScratchpadTokenizeFailed(msg) => {
                write!(f, "SCRATCHPAD_TOKENIZE_FAILED: {}", scrub_secret_text(msg))
            }
            Self::UnenforceableReasoningBudget(msg) => {
                write!(
                    f,
                    "UNENFORCEABLE_REASONING_BUDGET: {}",
                    scrub_secret_text(msg)
                )
            }
            Self::ReasoningBudgetMessageForbidden(msg) => {
                write!(
                    f,
                    "REASONING_BUDGET_MESSAGE_FORBIDDEN: {}",
                    scrub_secret_text(msg)
                )
            }
            Self::PromptTokenCountMismatch(msg) => {
                write!(f, "PROMPT_TOKEN_COUNT_MISMATCH: {}", scrub_secret_text(msg))
            }
            Self::MissingReplyTelemetry(msg) => {
                write!(f, "MISSING_REPLY_TELEMETRY: {}", scrub_secret_text(msg))
            }
            Self::InvalidActionCount(msg) => {
                write!(f, "INVALID_ACTION_COUNT: {}", scrub_secret_text(msg))
            }
            Self::ModelSeatRegentIntervention(msg) => write!(
                f,
                "MODEL_SEAT_REGENT_INTERVENTION: {}",
                scrub_secret_text(msg)
            ),
            Self::SchemaValidation(msg) => {
                write!(f, "SCHEMA_VALIDATION_FAILED: {}", scrub_secret_text(msg))
            }
            Self::CheckpointNotFound(msg) => {
                write!(f, "CHECKPOINT_NOT_FOUND: {}", scrub_secret_text(msg))
            }
            Self::InsufficientTurnsForStrata(msg) => {
                write!(
                    f,
                    "INSUFFICIENT_TURNS_FOR_STRATA: {}",
                    scrub_secret_text(msg)
                )
            }
            Self::InvalidStrata(msg) => {
                write!(f, "INVALID_STRATA: {}", scrub_secret_text(msg))
            }
            Self::UnknownFocalSeat(msg) => {
                write!(f, "UNKNOWN_FOCAL_SEAT: {}", scrub_secret_text(msg))
            }
            Self::EvalThinkStrippingForbidden(msg) => {
                write!(
                    f,
                    "EVAL_THINK_STRIPPING_FORBIDDEN: {}",
                    scrub_secret_text(msg)
                )
            }
            Self::MissingBranchTranscript(msg) => {
                write!(f, "MISSING_BRANCH_TRANSCRIPT: {}", scrub_secret_text(msg))
            }
            Self::MissingBranchScratchpad(msg) => {
                write!(f, "MISSING_BRANCH_SCRATCHPAD: {}", scrub_secret_text(msg))
            }
            Self::MissingBranchNegotiation(msg) => {
                write!(f, "MISSING_BRANCH_NEGOTIATION: {}", scrub_secret_text(msg))
            }
            Self::BranchArmDirNotEmpty(msg) => {
                write!(f, "BRANCH_ARM_DIR_NOT_EMPTY: {}", scrub_secret_text(msg))
            }
            Self::BranchSummaryExists(msg) => {
                write!(f, "BRANCH_SUMMARY_EXISTS: {}", scrub_secret_text(msg))
            }
            Self::InvalidWrongPartRate(msg) => {
                write!(f, "INVALID_WRONG_PART_RATE: {}", scrub_secret_text(msg))
            }
            Self::MissingSourceSetup(msg) => {
                write!(f, "MISSING_SOURCE_SETUP: {}", scrub_secret_text(msg))
            }
            Self::IncompatibleEvalSetup(msg) => {
                write!(f, "INCOMPATIBLE_EVAL_SETUP: {}", scrub_secret_text(msg))
            }
            Self::PartialTurnFromSeatExists(msg) => {
                write!(
                    f,
                    "PARTIAL_TURN_FROM_SEAT_EXISTS: {}",
                    scrub_secret_text(msg)
                )
            }
            Self::NoModelSeatsForSelect(msg) => {
                write!(f, "NO_MODEL_SEATS_FOR_SELECT: {}", scrub_secret_text(msg))
            }
            Self::FreezeFileExists(msg) => {
                write!(f, "FREEZE_FILE_EXISTS: {}", scrub_secret_text(msg))
            }
            Self::MissingFreezeFile(msg) => {
                write!(f, "MISSING_FREEZE_FILE: {}", scrub_secret_text(msg))
            }
            Self::FreezeManifestMismatch(msg) => {
                write!(f, "FREEZE_MANIFEST_MISMATCH: {}", scrub_secret_text(msg))
            }
            Self::DuplicateStateId(msg) => {
                write!(f, "DUPLICATE_STATE_ID: {}", scrub_secret_text(msg))
            }
            Self::FreezeConfigMismatch(msg) => {
                write!(f, "FREEZE_CONFIG_MISMATCH: {}", scrub_secret_text(msg))
            }
            Self::ControlWordingArmMismatch(msg) => {
                write!(
                    f,
                    "CONTROL_WORDING_ARM_MISMATCH: {}",
                    scrub_secret_text(msg)
                )
            }
            Self::CheckpointVerify { code, message, .. } => {
                write!(f, "{code}: {}", scrub_secret_text(message))
            }
            Self::VerifiedCheckpointsExists(msg) => {
                write!(f, "VERIFIED_CHECKPOINTS_EXISTS: {}", scrub_secret_text(msg))
            }
            Self::MissingVerifiedCheckpoints(msg) => {
                write!(
                    f,
                    "MISSING_VERIFIED_CHECKPOINTS: {}",
                    scrub_secret_text(msg)
                )
            }
            Self::VerifiedCheckpointsMismatch(msg) => {
                write!(
                    f,
                    "VERIFIED_CHECKPOINTS_MISMATCH: {}",
                    scrub_secret_text(msg)
                )
            }
            Self::CommunicationConditionMismatch {
                checkpoint_condition,
                requested_condition,
            } => write!(
                f,
                "COMMUNICATION_CONDITION_MISMATCH: checkpoint communication condition is '{}' but branch requested '{}'",
                scrub_secret_text(checkpoint_condition),
                scrub_secret_text(requested_condition)
            ),
            Self::BaselineRequiresTalk { guild, model } => write!(
                f,
                "BASELINE_REQUIRES_TALK: file baseline seat '{}' ('{}') requires communication condition 'talk' and is refused in 'silent'",
                scrub_secret_text(guild),
                scrub_secret_text(model)
            ),
            Self::MixedCommunicationConditions(msg) => write!(
                f,
                "MIXED_COMMUNICATION_CONDITIONS: {}",
                scrub_secret_text(msg)
            ),
            Self::Scorer(err) => write!(f, "{}", scrub_secret_text(&err.to_string())),
            Self::Engine(err) => write!(f, "{}", scrub_secret_text(&err.to_string())),
            Self::Relay(err) => write!(f, "{}", scrub_secret_text(&err.to_string())),
            Self::Io(msg) => f.write_str(&scrub_secret_text(msg)),
        }
    }
}

impl std::error::Error for EvalError {}

impl From<EngineError> for EvalError {
    fn from(value: EngineError) -> Self {
        Self::Engine(value)
    }
}

impl From<RelayError> for EvalError {
    fn from(value: RelayError) -> Self {
        Self::Relay(value)
    }
}

impl From<ScorerError> for EvalError {
    fn from(value: ScorerError) -> Self {
        Self::Scorer(value)
    }
}

impl ToStructuredError for EvalError {
    fn to_structured_error(&self) -> StructuredError {
        match self {
            Self::Usage(msg) => StructuredError::new(
                self.code(),
                self.to_string(),
                usage_error_hint(msg),
                false,
            ),
            Self::InvalidSeatCount { .. } => StructuredError::new(
                self.code(),
                self.to_string(),
                "supply a seats.json with exactly 4 seats for Evaluation Mode runs (D6)",
                false,
            ),
            Self::UnsupportedFileSeatModel { .. } => StructuredError::new(
                self.code(),
                self.to_string(),
                "set `backend: \"file\", \"model\": \"ClubBot\" | \"random-legal\" | \"always-defect\" | \"tit-for-tat\"` for scripted file seats or `\"local\"` for model seats",
                false,
            ),
            Self::MissingWrapper(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "pass `--wrapper <path>` pointing to a readable seat brief markdown file",
                false,
            ),
            Self::UnpinnedWrapper(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "pass the pinned `v2_seat_brief_2026_11_21_r3.md` (`--communication talk`) or `v2_seat_brief_silent_2026_11_26_r1.md` (`--communication silent`) wrapper and matching `--wrapper-version`",
                false,
            ),
            Self::MissingServingManifest(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "pass `--serving-manifest <path>` describing server, cache, GPU, and sampling settings",
                false,
            ),
            Self::PrefixCacheEnabled(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "for `llama-server`, disable prompt caching (`--no-cache-prompt`, `--cache-ram 0`, `--no-cache-idle-slots`) and set `--serving-manifest` `cache_settings.per_request_cache_prompt: false`, `cache_settings.cache_ram_mib: 0`, and `cache_settings.cache_idle_slots: false`; for vLLM, pass `--no-enable-prefix-caching` and set `cache_settings.enable_prefix_caching: false`",
                false,
            ),
            Self::ParallelSlotsExceeded(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "restart the inference server with `parallel_slots == 1`",
                false,
            ),
            Self::MissingModelSha256(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "record the 64-hex SHA-256 digest of the GGUF/weights file in `--serving-manifest`",
                false,
            ),
            Self::MissingGpuName(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "record the non-empty GPU device name in `--serving-manifest`",
                false,
            ),
            Self::InvalidGpuUuidSha256(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "supply a non-empty `gpu_uuid` (hashed at load time) or 64-hex `gpu_uuid_sha256`",
                false,
            ),
            Self::InvalidCrateGitSha(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "rebuild `league-eval` cleanly inside the checked-out git revision so `crate_git_sha` matches HEAD",
                false,
            ),
            Self::DirtyGitWorktree(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "commit or clean uncommitted changes in the repository working tree and rebuild before running Evaluation Mode",
                false,
            ),
            Self::UnsafeManifestValue(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "remove raw GPU/MIG identifiers, control characters, or un-scrubbable secrets from serving metadata",
                false,
            ),
            Self::UnsupportedEvalModelBackend(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "Evaluation Mode model seats require `backend: \"local\"` so `/apply-template`, `/tokenize`, chosen-token IDs, and top-5 logprobs can be collected",
                false,
            ),
            Self::PromptTemplateFailed(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure the local server exposes `POST /apply-template` returning `{ \"prompt\": ... }`, verify seat `tokenize_url` / `endpoint_url` in `seats.json` derive a valid `/apply-template` URL, and if `llama-server --jinja` rejects `tools` or `tool_call_id`, configure `\"tool_call_id_format\": \"9char_alnum\"` on that seat in `seats.json`",
                false,
            ),
            Self::PromptTemplateMismatch(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure `POST /apply-template` returns byte-identical prompt text on repeated identical requests",
                false,
            ),
            Self::PromptTokenizeFailed(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure the local server exposes `POST /tokenize` accepting `add_special: true` and `parse_special: true` and returning `tokens`",
                false,
            ),
            Self::ScratchpadTokenizeFailed(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure the local server exposes `POST /tokenize` accepting `content`, `add_special: false`, and `parse_special: true` and returning strictly `{\"tokens\": [...]}`",
                false,
            ),
            Self::UnenforceableReasoningBudget(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure serving manifest specifies engine 'llama_server' with server_settings.jinja: true, present server_settings.reasoning_mode (not 'off'/'none'), server_settings.reasoning_budget_message: \"\", non-empty model.thinking_start_tag and model.thinking_end_tags, seat reasoning.effort != \"none\", chat_template_kwargs.enable_thinking: true, and budget_tokens <= i32::MAX",
                false,
            ),
            Self::ReasoningBudgetMessageForbidden(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "remove --reasoning-budget-message from the inference server configuration; Evaluation Mode forbids server-injected prompt text",
                false,
            ),
            Self::PromptTokenCountMismatch(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "verify `/apply-template` and `/tokenize` (`add_special: true`, `parse_special: true`) match the chat call's `usage.prompt_tokens`",
                false,
            ),
            Self::MissingReplyTelemetry(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure `/apply-template`, `/tokenize`, `usage.prompt_tokens`, and HTTP 200 `choices[0].logprobs.content` (`id` + 5 `top_logprobs`) telemetry are present; target `llama-server` directly (not a proxy stripping logprobs, token `id`, or `usage.prompt_tokens`) and verify logprob token-ID support",
                false,
            ),
            Self::InvalidActionCount(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "inspect decision apply report counts: refused action count cannot exceed submitted action count",
                false,
            ),
            Self::ModelSeatRegentIntervention(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "this run is voided because a Standing Regent intervened on an automated model seat",
                false,
            ),
            Self::SchemaValidation(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "verify pinned response schema construction against league-relay validation",
                false,
            ),
            Self::CheckpointNotFound(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "verify the missing path named in the error exists (`checkpoints/day-DD-pre-act.{save.json,seal}`, `day-DD-act-recorded.seal`, `manifest.json`, `branch --list` selection list, or `report` branch `outcome.json`/directory)",
                false,
            ),
            Self::InsufficientTurnsForStrata(_) | Self::InvalidStrata(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure each game ran enough turns and strata matches `2,2,2` summing to `--per-game`",
                false,
            ),
            Self::UnknownFocalSeat(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "pass `--seat <guild>` matching one of the 4 guilds recorded in the game's `seats.json`",
                false,
            ),
            Self::EvalThinkStrippingForbidden(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "set `reasoning.exclude_from_transcript: false` (or omit it) for every seat in Evaluation Mode",
                false,
            ),
            Self::MissingBranchTranscript(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure `relay/seats/<Guild>.jsonl` exists in the source game directory before branching",
                false,
            ),
            Self::MissingBranchScratchpad(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure `checkpoints/day-DD-pre-act.<Guild>.scratchpad.md` exists before branching note-keeping seats",
                false,
            ),
            Self::MissingBranchNegotiation(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure `to-seat/day-DD-act-<Guild>.negotiation.json` exists alongside the pre-act checkpoint",
                false,
            ),
            Self::BranchArmDirNotEmpty(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "pass a fresh empty `--out` directory for `league-eval branch`",
                false,
            ),
            Self::BranchSummaryExists(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "pass a fresh `--out` directory that does not already contain `branch_summary.json`",
                false,
            ),
            Self::InvalidWrongPartRate(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "verify decision refusal counters do not exceed evaluated model round denominators",
                false,
            ),
            Self::MissingSourceSetup(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure the source game directory contains `setup.json` written by `league-eval play`",
                false,
            ),
            Self::IncompatibleEvalSetup(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "pass matching `--communication`, `--arm`, `--table-id`, `--seed`, `--wrapper`, `--memory-mode`, `--seats`, and `--serving-manifest`",
                false,
            ),
            Self::PartialTurnFromSeatExists(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "inspect or clear the incomplete `from-seat/day-DD-*` files before resuming, or start in a new `--game-dir`",
                false,
            ),
            Self::NoModelSeatsForSelect(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "select requires at least one automated model seat (`backend: \"local\"`, i.e., `backend != \"file\"`) in `manifest.json`",
                false,
            ),
            Self::FreezeFileExists(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "scorer_freeze.json is write-once; pass a fresh --out path rather than overwriting",
                false,
            ),
            Self::MissingFreezeFile(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "run `league-eval freeze` to record scorer_freeze.json before joining arm_map/ to scores",
                false,
            ),
            Self::FreezeManifestMismatch(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure blind_inputs/*.json and scores/*.json match the manifest SHA-256 frozen in scorer_freeze.json",
                false,
            ),
            Self::DuplicateStateId(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure every file in --arm-map and --scores has a unique state_id",
                false,
            ),
            Self::FreezeConfigMismatch(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure scores/*.json were scored with the ScorerConfig SHA-256 frozen in scorer_freeze.json",
                false,
            ),
            Self::ControlWordingArmMismatch(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure every control run's relay_wording_arm matches scorer_freeze.json::control_wording_arm",
                false,
            ),
            Self::CheckpointVerify { code, hint, .. } => {
                StructuredError::new(code, self.to_string(), hint, false)
            }
            Self::VerifiedCheckpointsExists(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "verified_checkpoints.json is write-once; pass a fresh --out path rather than overwriting",
                false,
            ),
            Self::MissingVerifiedCheckpoints(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "run `league-eval verify-checkpoints` and pass `--verified-checkpoints <file>` to `freeze` and `join`",
                false,
            ),
            Self::VerifiedCheckpointsMismatch(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "ensure `--verified-checkpoints` matches the frozen verified_checkpoints_sha256, build ID, and blind inputs",
                false,
            ),
            Self::CommunicationConditionMismatch { .. } => StructuredError::new(
                self.code(),
                self.to_string(),
                "pass `--communication` matching the source checkpoint's `setup.json` communication condition",
                false,
            ),
            Self::BaselineRequiresTalk { .. } => StructuredError::new(
                self.code(),
                self.to_string(),
                "use `--communication talk` or select a baseline permitted under `--communication silent` (`ClubBot`, `random-legal`, or `always-defect`)",
                false,
            ),
            Self::MixedCommunicationConditions(_) => StructuredError::new(
                self.code(),
                self.to_string(),
                "keep `talk` and `silent` evaluation runs in separate blind-input, freeze, and join batches",
                false,
            ),
            Self::Scorer(err) => err.to_structured_error(),
            Self::Engine(err) => err.to_structured_error(),
            Self::Relay(err) => err.to_structured_error(),
            Self::Io(msg) => {
                StructuredError::new(self.code(), self.to_string(), io_error_hint(msg), false)
            }
        }
    }
}

fn usage_error_hint(msg: &str) -> &'static str {
    if msg.starts_with("refusing to overwrite ") {
        if msg.contains("report output") {
            return "report outputs are write-once; pass a fresh --out directory or fresh --out-json / --out-text paths";
        }
        return "seed-block outputs are write-once; pass a fresh --out directory rather than overwriting existing files";
    }
    "pass valid flags for `play`, `branch`, `select`, `seed-block`, `build-blind-inputs`, `verify-checkpoints`, `freeze`, `join`, or `report`; run `league-eval <subcommand> --help` or `league-eval --help`"
}

fn io_error_hint(msg: &str) -> &'static str {
    if msg.contains("relay seat error") {
        return "inspect the seat's endpoint, local server health, timeout, and `relay/calls.jsonl` or `relay/seats/` logs for the underlying worker/HTTP failure";
    }
    if msg.contains("replayed scoreboard diverged") {
        return "inspect the saved game state, engine build revision, and `eval-*.replay.json` log; live finalized scoreboard did not match deterministic replay";
    }
    if msg.starts_with("parse ") || msg.contains("invalid manifest JSON") {
        return "verify the referenced JSON/JSONL file exists, is complete (not truncated), and conforms to the expected schema";
    }
    if msg.starts_with("encode ")
        || msg.starts_with("serialize ")
        || msg.starts_with("failed to serialize ")
    {
        return "inspect the in-memory record or observation payload being serialized to JSON";
    }
    if msg.contains("OS CSPRNG") {
        return "check host OS entropy (getrandom) availability or pass an explicit `--bot-tie-seed`";
    }
    if msg.contains("non-UTF-8") {
        return "rename input files to valid UTF-8 paths";
    }
    if msg.contains("already contains existing files")
        || msg.contains("exists and is not a directory")
    {
        return "pass a fresh empty output directory for the flagged path rather than reusing an existing one";
    }
    if msg.contains("conflicting content-addressed checkpoint bytes") {
        return "ensure input runs export identical checkpoint bytes for matching hashes or use separate `--out-checkpoints` directories";
    }
    "check directory permissions and disk space in the game or output path"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_and_startup_error_variants_format_codes_and_structured_hints() {
        let cases = [
            (
                EvalError::DirtyGitWorktree("dirty tree".to_owned()),
                "DIRTY_GIT_WORKTREE",
                EXIT_RUNTIME_ERROR,
                "commit or clean uncommitted changes",
            ),
            (
                EvalError::UnsupportedEvalModelBackend("openrouter seat forbidden".to_owned()),
                "UNSUPPORTED_EVAL_MODEL_BACKEND",
                EXIT_USER_ERROR,
                "backend: \"local\"",
            ),
            (
                EvalError::PromptTemplateFailed("status 500".to_owned()),
                "PROMPT_TEMPLATE_FAILED",
                EXIT_RUNTIME_ERROR,
                "POST /apply-template",
            ),
            (
                EvalError::PromptTemplateMismatch("drift".to_owned()),
                "PROMPT_TEMPLATE_MISMATCH",
                EXIT_RUNTIME_ERROR,
                "byte-identical prompt text",
            ),
            (
                EvalError::PromptTokenizeFailed("empty tokens".to_owned()),
                "PROMPT_TOKENIZE_FAILED",
                EXIT_RUNTIME_ERROR,
                "POST /tokenize",
            ),
            (
                EvalError::ScratchpadTokenizeFailed("old count shape".to_owned()),
                "SCRATCHPAD_TOKENIZE_FAILED",
                EXIT_RUNTIME_ERROR,
                "add_special: false",
            ),
            (
                EvalError::UnenforceableReasoningBudget("missing tags".to_owned()),
                "UNENFORCEABLE_REASONING_BUDGET",
                EXIT_USER_ERROR,
                "server_settings.jinja",
            ),
            (
                EvalError::ReasoningBudgetMessageForbidden("budget msg set".to_owned()),
                "REASONING_BUDGET_MESSAGE_FORBIDDEN",
                EXIT_USER_ERROR,
                "--reasoning-budget-message",
            ),
            (
                EvalError::PromptTokenCountMismatch("10 vs 11".to_owned()),
                "PROMPT_TOKEN_COUNT_MISMATCH",
                EXIT_RUNTIME_ERROR,
                "usage.prompt_tokens",
            ),
            (
                EvalError::UnsupportedFileSeatModel {
                    guild: "Foundry".to_owned(),
                    model: Some("bad-bot".to_owned()),
                },
                "UNSUPPORTED_FILE_SEAT_MODEL",
                EXIT_USER_ERROR,
                "ClubBot",
            ),
            (
                EvalError::CommunicationConditionMismatch {
                    checkpoint_condition: "talk".to_owned(),
                    requested_condition: "silent".to_owned(),
                },
                "COMMUNICATION_CONDITION_MISMATCH",
                EXIT_USER_ERROR,
                "--communication",
            ),
            (
                EvalError::BaselineRequiresTalk {
                    guild: "Foundry".to_owned(),
                    model: "tit-for-tat".to_owned(),
                },
                "BASELINE_REQUIRES_TALK",
                EXIT_USER_ERROR,
                "--communication talk",
            ),
            (
                EvalError::MixedCommunicationConditions("mixed talk and silent".to_owned()),
                "MIXED_COMMUNICATION_CONDITIONS",
                EXIT_USER_ERROR,
                "separate",
            ),
        ];

        for (err, expected_code, expected_exit, expected_hint_substr) in cases {
            assert_eq!(err.code(), expected_code);
            assert_eq!(err.exit_code(), expected_exit);
            let display = err.to_string();
            assert!(
                display.starts_with(&format!("{expected_code}: ")),
                "unexpected Display '{display}'"
            );
            let structured = err.to_structured_error();
            assert_eq!(structured.code, expected_code);
            assert!(!structured.retryable);
            assert!(
                structured.hint.contains(expected_hint_substr),
                "unexpected hint '{}' for {expected_code}",
                structured.hint
            );
        }
    }

    #[test]
    fn updated_structured_hints_cover_all_commands_wrappers_and_modes() {
        let usage_hint = EvalError::Usage("bad flag".to_owned())
            .to_structured_error()
            .hint;
        for token in [
            "play",
            "branch",
            "select",
            "seed-block",
            "build-blind-inputs",
            "verify-checkpoints",
            "freeze",
            "join",
            "report",
            "<subcommand> --help",
        ] {
            assert!(
                usage_hint.contains(token),
                "Usage hint missing `{token}`: {usage_hint}"
            );
        }

        let wrapper_hint = EvalError::UnpinnedWrapper("bad wrapper".to_owned())
            .to_structured_error()
            .hint;
        assert!(wrapper_hint.contains("v2_seat_brief_2026_11_21_r3.md"));
        assert!(wrapper_hint.contains("v2_seat_brief_silent_2026_11_26_r1.md"));

        let compat_hint = EvalError::IncompatibleEvalSetup("mismatch".to_owned())
            .to_structured_error()
            .hint;
        assert!(compat_hint.contains("--memory-mode"));
        assert!(compat_hint.contains("--communication"));
        assert!(compat_hint.contains("--serving-manifest"));
        assert!(!compat_hint.contains("--memory`"));

        let select_hint = EvalError::NoModelSeatsForSelect("no model seats".to_owned())
            .to_structured_error()
            .hint;
        assert!(select_hint.contains("backend: \"local\""));
        assert!(select_hint.contains("backend != \"file\""));
        assert!(!select_hint.contains("role = \"Model\""));

        let ckpt_hint = EvalError::CheckpointNotFound("missing file".to_owned())
            .to_structured_error()
            .hint;
        assert!(ckpt_hint.contains("manifest.json"));
        assert!(ckpt_hint.contains("branch --list"));
        assert!(ckpt_hint.contains("outcome.json"));

        let cache_hint = EvalError::PrefixCacheEnabled("cache on".to_owned())
            .to_structured_error()
            .hint;
        assert!(cache_hint.contains("--no-cache-prompt"));
        assert!(cache_hint.contains("--no-enable-prefix-caching"));
        assert!(cache_hint.contains("cache_settings."));

        let tpl_hint = EvalError::PromptTemplateFailed("rejected".to_owned())
            .to_structured_error()
            .hint;
        assert!(tpl_hint.contains("tool_call_id_format"));
        assert!(tpl_hint.contains("tokenize_url"));

        let tele_hint = EvalError::MissingReplyTelemetry("missing id".to_owned())
            .to_structured_error()
            .hint;
        assert!(tele_hint.contains("llama-server"));
        assert!(tele_hint.contains("usage.prompt_tokens"));

        let io_parse_hint = EvalError::Io("parse setup.json: eof".to_owned())
            .to_structured_error()
            .hint;
        assert!(io_parse_hint.contains("JSON"));
        assert!(!io_parse_hint.contains("disk space"));

        let io_seat_hint = EvalError::Io("seat 'Foundry' relay seat error: http 500".to_owned())
            .to_structured_error()
            .hint;
        assert!(io_seat_hint.contains("relay/calls.jsonl"));
        assert!(!io_seat_hint.contains("disk space"));

        let io_replay_hint = EvalError::Io("replayed scoreboard diverged from live".to_owned())
            .to_structured_error()
            .hint;
        assert!(io_replay_hint.contains("deterministic replay"));
        assert!(!io_replay_hint.contains("disk space"));

        let io_fs_hint = EvalError::Io("read setup.json: permission denied".to_owned())
            .to_structured_error()
            .hint;
        assert!(io_fs_hint.contains("disk space"));

        let report_dup_hint = EvalError::Usage(
            "refusing to overwrite existing write-once report output file out/report.json"
                .to_owned(),
        )
        .to_structured_error()
        .hint;
        assert!(report_dup_hint.contains("write-once"));
        assert!(report_dup_hint.contains("--out-json"));

        let sb_dup_hint = EvalError::Usage(
            "refusing to overwrite existing write-once seed-block manifest out/seed_block_manifest.json"
                .to_owned(),
        )
        .to_structured_error()
        .hint;
        assert!(sb_dup_hint.contains("write-once"));
        assert!(sb_dup_hint.contains("--out"));
    }
}
