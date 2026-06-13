#[derive(Debug)]
pub enum FlowError {
    Cancelled,
    Other(String),
}

impl std::fmt::Display for FlowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlowError::Cancelled => write!(f, "cancelled"),
            FlowError::Other(s) => write!(f, "{}", s),
        }
    }
}

impl From<String> for FlowError {
    fn from(s: String) -> Self {
        if s == "cancelled" {
            FlowError::Cancelled
        } else {
            FlowError::Other(s)
        }
    }
}

impl From<&str> for FlowError {
    fn from(s: &str) -> Self {
        if s == "cancelled" {
            FlowError::Cancelled
        } else {
            FlowError::Other(s.to_string())
        }
    }
}