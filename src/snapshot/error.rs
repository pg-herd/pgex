use std::fmt;

#[derive(Debug)]
pub enum SnapshotScopeError<E> {
    Setup(anyhow::Error),
    SourceLost(anyhow::Error),
    Work(E),
    Rollback {
        error: anyhow::Error,
        prior_failure: Option<Box<Self>>,
    },
}

impl<E> SnapshotScopeError<E> {
    /// Preserve the original failure when closing the exporter also fails.
    pub fn after_rollback<T>(
        result: Result<T, Self>,
        rollback: anyhow::Result<()>,
    ) -> Result<T, Self> {
        match rollback {
            Ok(()) => result,
            Err(error) => Err(Self::Rollback {
                error,
                prior_failure: result.err().map(Box::new),
            }),
        }
    }
}

impl<E: fmt::Display> fmt::Display for SnapshotScopeError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(error) => write!(f, "Source reader setup: {error:#}"),
            Self::SourceLost(error) => write!(f, "{error:#}"),
            Self::Work(error) => write!(f, "Source reader callback: {error:#}"),
            Self::Rollback {
                error,
                prior_failure,
            } => {
                if let Some(failure) = prior_failure {
                    write!(f, "{failure}. ")?;
                }
                write!(f, "Source rollback failed: {error:#}")
            }
        }
    }
}

impl<E: fmt::Debug + fmt::Display> std::error::Error for SnapshotScopeError<E> {}
