use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

pub(super) fn setup_logging(config: &crate::config::Config) -> WorkerGuard {
    let file_appender = tracing_appender::rolling::daily(&config.log.dir, &config.log.file);
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    let level: tracing::Level = config.log.level.parse().unwrap_or(tracing::Level::INFO);

    // A program that runs oproxy may have its own logging, which stays.
    let _ = tracing_subscriber::registry()
        .with(EnvFilter::from_default_env().add_directive(level.into()))
        .with(tracing_subscriber::fmt::layer())
        .with(tracing_subscriber::fmt::layer().with_writer(non_blocking))
        .try_init();

    guard
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logging_that_is_set_up_already_stays() {
        let _ = tracing_subscriber::registry().try_init();
        let mut config = crate::config::Config::default();
        let directory = std::env::temp_dir().join(format!("oproxy-{}", uuid::Uuid::new_v4()));
        config.log.dir = directory.clone();
        drop(setup_logging(&config));
        let _ = std::fs::remove_dir_all(directory);
    }
}
