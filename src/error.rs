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

impl std::error::Error for FlowError {}

impl From<std::io::Error> for FlowError {
    fn from(value: std::io::Error) -> Self {
        Self::Other(value.to_string())
    }
}

impl From<rustix::io::Errno> for FlowError {
    fn from(value: rustix::io::Errno) -> Self {
        std::io::Error::from(value).into()
    }
}
