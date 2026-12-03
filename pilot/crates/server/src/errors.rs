use pilot_proto::message::Msg;

/// A handler failure with a protocol error code.
#[derive(Debug)]
pub struct HandlerError {
    pub code: &'static str,
    pub message: String,
}

impl HandlerError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new("forbidden", message)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid", message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new("unsupported", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
}

impl std::fmt::Display for HandlerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for HandlerError {}

/// Convert any error into a protocol `Err` frame, preserving `HandlerError`
/// codes and mapping everything else to `internal`.
pub fn to_err_msg(err: &anyhow::Error) -> Msg {
    if let Some(handler) = err.downcast_ref::<HandlerError>() {
        Msg::err(handler.code, handler.message.clone())
    } else {
        Msg::err("internal", err.to_string())
    }
}
