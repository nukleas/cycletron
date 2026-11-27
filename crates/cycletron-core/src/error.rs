use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("corpus error: {0}")]
    Corpus(String),
}

pub type Result<T> = std::result::Result<T, Error>;
