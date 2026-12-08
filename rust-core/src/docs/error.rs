use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconciliationObservation {
    PriorRevision,
    OtherRevision,
    ReadUnavailable,
    JournalChanged,
}

impl ReconciliationObservation {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PriorRevision => "prior_revision",
            Self::OtherRevision => "other_revision",
            Self::ReadUnavailable => "read_unavailable",
            Self::JournalChanged => "journal_changed",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "prior_revision" => Self::PriorRevision,
            "other_revision" => Self::OtherRevision,
            "journal_changed" => Self::JournalChanged,
            _ => Self::ReadUnavailable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocsDiagnostic {
    PreflightFailed,
    SaveTimeout,
    SaveConnectionFailed,
    SaveHttpFailure,
    SaveResponseInvalidJson,
    SaveBridgeFailed,
    SaveAckInvalid,
    WorkerReplyTimeout,
    WorkerUnavailable,
    WorkerResponseInvalid,
}

impl DocsDiagnostic {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PreflightFailed => "preflight_failed",
            Self::SaveTimeout => "save_timeout",
            Self::SaveConnectionFailed => "save_connection_failed",
            Self::SaveHttpFailure => "save_http_failure",
            Self::SaveResponseInvalidJson => "save_response_invalid_json",
            Self::SaveBridgeFailed => "save_bridge_failed",
            Self::SaveAckInvalid => "save_ack_invalid",
            Self::WorkerReplyTimeout => "worker_reply_timeout",
            Self::WorkerUnavailable => "worker_unavailable",
            Self::WorkerResponseInvalid => "worker_response_invalid",
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "preflight_failed" => Some(Self::PreflightFailed),
            "save_timeout" => Some(Self::SaveTimeout),
            "save_connection_failed" => Some(Self::SaveConnectionFailed),
            "save_http_failure" => Some(Self::SaveHttpFailure),
            "save_response_invalid_json" => Some(Self::SaveResponseInvalidJson),
            "save_bridge_failed" => Some(Self::SaveBridgeFailed),
            "save_ack_invalid" => Some(Self::SaveAckInvalid),
            "worker_reply_timeout" => Some(Self::WorkerReplyTimeout),
            "worker_unavailable" => Some(Self::WorkerUnavailable),
            "worker_response_invalid" => Some(Self::WorkerResponseInvalid),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocsErrorCode {
    DocsWebNotSent,
    DocsWebUnavailable,
    DocsWebAuthRequired,
    DocsWebUncertain,
    DocsWebConflict,
    DocsWebTitleUnconfirmed,
    DocsWebCreateUncertain,
    DocsWebLinkUncertain,
    DocsWebSplitFailed,
    RemoteMissing,
    SourceQuota,
    SpareSlotNeeded,
    ReconciliationRequired(ReconciliationObservation),
    PublicInputError(String),
    SqliteError(String),
    Other(String),
}

impl DocsErrorCode {
    pub fn code_str(&self) -> &str {
        match self {
            Self::DocsWebNotSent => "docs_web_not_sent",
            Self::DocsWebUnavailable => "docs_web_unavailable",
            Self::DocsWebAuthRequired => "docs_web_auth_required",
            Self::DocsWebUncertain => "docs_web_uncertain",
            Self::DocsWebConflict => "docs_web_conflict",
            Self::DocsWebTitleUnconfirmed => "docs_web_title_unconfirmed",
            Self::DocsWebCreateUncertain => "docs_web_create_uncertain",
            Self::DocsWebLinkUncertain => "docs_web_link_uncertain",
            Self::DocsWebSplitFailed => "docs_web_split_failed",
            Self::RemoteMissing => "remote_missing",
            Self::SourceQuota => "SourceQuota",
            Self::SpareSlotNeeded => "SpareSlotNeeded",
            Self::ReconciliationRequired(_) => "docs_web_reconciliation_required",
            Self::PublicInputError(_) => "public_input_error",
            Self::SqliteError(_) => "sqlite_error",
            Self::Other(code) => code.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsWebError {
    pub code: DocsErrorCode,
    pub definitely_not_sent: bool,
    pub diagnostic: Option<DocsDiagnostic>,
}

impl DocsWebError {
    pub fn new(code: DocsErrorCode) -> Self {
        Self {
            code,
            definitely_not_sent: false,
            diagnostic: None,
        }
    }

    pub fn not_sent(mut self) -> Self {
        self.definitely_not_sent = true;
        self
    }

    pub fn with_diagnostic(mut self, diagnostic: Option<DocsDiagnostic>) -> Self {
        self.diagnostic = diagnostic;
        self
    }

    pub fn reconciliation(observation: ReconciliationObservation) -> Self {
        Self::new(DocsErrorCode::ReconciliationRequired(observation))
    }

    pub fn public_input(msg: impl Into<String>) -> Self {
        Self::new(DocsErrorCode::PublicInputError(msg.into())).not_sent()
    }

    pub fn observation(&self) -> Option<&ReconciliationObservation> {
        match &self.code {
            DocsErrorCode::ReconciliationRequired(obs) => Some(obs),
            _ => None,
        }
    }

    pub fn is_not_sent(&self) -> bool {
        self.definitely_not_sent || self.code == DocsErrorCode::DocsWebNotSent
    }
}

impl fmt::Display for DocsWebError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            DocsErrorCode::PublicInputError(msg) => write!(f, "{msg}"),
            DocsErrorCode::SqliteError(msg) => write!(f, "SQLite error: {msg}"),
            DocsErrorCode::ReconciliationRequired(obs) => {
                write!(
                    f,
                    "Google Docs web sync could not confirm the operation (reconciliation required: {})",
                    obs.as_str()
                )
            }
            _ => write!(
                f,
                "Google Docs web sync could not confirm the operation ({})",
                self.code.code_str()
            ),
        }
    }
}

impl std::error::Error for DocsWebError {}

impl From<rusqlite::Error> for DocsWebError {
    fn from(err: rusqlite::Error) -> Self {
        Self::new(DocsErrorCode::SqliteError(err.to_string()))
    }
}

pub type Result<T> = std::result::Result<T, DocsWebError>;
