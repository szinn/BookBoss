use anyhow::{Context, Result};
use tracing::{Subscriber, level_filters::LevelFilter, subscriber::set_global_default};
use tracing_log::LogTracer;
use tracing_subscriber::{
    EnvFilter, Registry,
    filter::Targets,
    fmt::{MakeWriter, format::FmtSpan},
    layer::SubscriberExt,
};

pub fn init_logging() -> Result<()> {
    LogTracer::init_with_filter(log::LevelFilter::Off).context("Unable to setup log tracer")?;

    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    set_global_default(build_subscriber(env_filter, std::io::stdout)?).context("Failed to set tracing subscriber xxx")?;

    Ok(())
}

fn build_subscriber<W>(env_filter: EnvFilter, writer: W) -> Result<impl Subscriber + Send + Sync>
where
    W: for<'w> MakeWriter<'w> + Send + Sync + 'static,
{
    let env_filter = env_filter
        .add_directive("sqlx::postgres::notice=off".parse()?)
        .add_directive("sqlx::query=off".parse()?)
        .add_directive("sea_orm=off".parse()?)
        .add_directive("dioxus_core=off".parse()?)
        .add_directive("dioxus_server::server=off".parse()?)
        .add_directive("dioxus_signals::signal=off".parse()?)
        .add_directive("dioxus_hooks::use_resource=off".parse()?)
        .add_directive("warnings::warnings=off".parse()?)
        .add_directive("hyper::proto=off".parse()?)
        .add_directive("hyper::client=off".parse()?)
        .add_directive("hyper_util::client=off".parse()?)
        .add_directive("axum::serve=off".parse()?)
        .add_directive("axum_session::handler=off".parse()?)
        .add_directive("axum_session::service=off".parse()?)
        .add_directive("axum_session_auth::service=off".parse()?)
        .add_directive("h2=off".parse()?)
        .add_directive("rustls=off".parse()?)
        .add_directive("tokio_util=off".parse()?)
        .add_directive("tower_http=off".parse()?)
        .add_directive("reqwest=off".parse()?)
        .add_directive("simple_crypt=off".parse()?);

    let formatting_layer = tracing_subscriber::fmt::layer()
        .with_span_events(FmtSpan::NEW | FmtSpan::CLOSE)
        .with_ansi(false)
        .with_writer(writer);

    let guard = session_id_guard(&env_filter);

    Ok(Registry::default().with(env_filter).with(guard).with(formatting_layer))
}

/// Drops the library messages that can contain a live session ID. `RUST_LOG`
/// can get around the `off` rules above with a more specific rule, but not
/// around this.
///
/// Matches by the start of the target, so `axum_session` also covers
/// `axum_session_auth`. When updating `axum_session`, SeaORM or Dioxus, check
/// their messages again.
fn session_id_guard(env_filter: &EnvFilter) -> Targets {
    // The higher maximum of the two filters wins, and a raised one would turn
    // on spans that `env_filter` hides.
    let max_level = env_filter.max_level_hint().unwrap_or(LevelFilter::TRACE);
    let library_level = max_level.min(LevelFilter::INFO);

    Targets::new()
        .with_default(max_level)
        .with_target("axum_session", library_level)
        .with_target("sea_orm", library_level)
        .with_target("dioxus_fullstack::payloads::files", LevelFilter::OFF)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        sync::{Arc, Mutex},
    };

    use bb_core::auth::NewSession;
    use bb_database::DatabaseConfig;
    use chrono::{TimeDelta, Utc};
    use tracing::{
        Instrument, Span,
        subscriber::{set_default, with_default},
    };

    use super::*;

    const SESSION_ID: &str = "made-up-session-id";

    const RULES: &[&str] = &[
        "info",
        "debug",
        "trace",
        "sea_orm::database=debug",
        "sea_orm::database::transaction=debug",
        "sea_orm::database[execute_raw]=trace",
        "sea_orm::driver=trace",
        "sea_orm_migration::migrator=trace",
        "axum_session::service[{message}]=trace",
        "axum_session::service[{renew}]=trace",
        "axum_session::handler[{message}]=debug",
        "axum_session_auth::service[{message}]=trace",
        "dioxus_fullstack::payloads::files=info",
        "[{request_id}]=trace",
    ];

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Output {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Output {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn subscriber(rule: &str) -> (impl Subscriber + Send + Sync, Output) {
        let output = Output::default();
        let writer = output.clone();
        let subscriber = build_subscriber(EnvFilter::try_new(rule).unwrap(), move || writer.clone()).unwrap();
        (subscriber, output)
    }

    fn logged(rule: &str, emit: impl FnOnce()) -> String {
        let (subscriber, output) = subscriber(rule);
        with_default(subscriber, emit);
        output.text()
    }

    fn request_span() -> Span {
        tracing::trace_span!(target: "bb_frontend::server", "", request_id = ?"1")
    }

    /// Targets, levels, fields and texts copied from axum_session 0.23.3,
    /// axum_session_auth 0.23.1, sea-orm 2.0.4 and dioxus-fullstack 0.7.10.
    fn emit_library_messages() {
        tracing::debug!(target: "axum_session::service", "Session {} did not exist in Database. So it was Recreated.", SESSION_ID);
        tracing::trace!(
            target: "axum_session::service",
            renew = false,
            storable = true,
            destroy = false,
            loaded = true,
            "Session id: {}",
            SESSION_ID
        );
        tracing::debug!(target: "axum_session::service", "Session id {}: was saved to the database.", SESSION_ID);
        tracing::debug!(target: "axum_session::handler", "Session id {}: was saved to the database.", SESSION_ID);
        tracing::debug!(target: "axum_session_auth::service", "user id: {} found in cache", 1);

        let statement = format!(r#"SELECT * FROM "sessions" WHERE "id" = '{SESSION_ID}'"#);
        tracing::trace_span!(target: "sea_orm::database::transaction", "execute_raw", this = "DatabaseTransaction").in_scope(|| {
            tracing::debug!(target: "sea_orm::database::transaction", "{}", statement);
        });
        tracing::debug!(target: "sea_orm::driver::sqlx_sqlite", "{}", statement);
        tracing::debug!(target: "sea_orm_migration::migrator", "{}", statement);

        tracing::info!(
            target: "dioxus_fullstack::payloads::files",
            "Extracting FileUpload from request: Request {{ headers: {{\"cookie\": \"session={}\"}} }}",
            SESSION_ID
        );
    }

    #[test]
    fn no_rule_logs_a_session_id() {
        for rule in RULES {
            let log = logged(&format!("{rule},bb_core=debug"), || {
                request_span().in_scope(|| {
                    emit_library_messages();
                    tracing::debug!(target: "bb_core::auth", "BookBoss debug message");
                });
            });

            for text in [SESSION_ID, "axum_session", "sea_orm", "dioxus_fullstack"] {
                assert!(!log.contains(text), "RUST_LOG={rule} logged {text}:\n{log}");
            }
            assert!(log.contains("BookBoss debug message"), "RUST_LOG={rule} hid BookBoss's message:\n{log}");
        }
    }

    /// Uses the real SeaORM, so a renamed target shows up here.
    #[tokio::test]
    async fn no_rule_logs_the_sql_of_a_stored_session() {
        for rule in RULES {
            let (subscriber, output) = subscriber(&format!("{rule},bb_core=debug"));
            let _guard = set_default(subscriber);

            async {
                let database = bb_database::open_database(&DatabaseConfig {
                    database_url: "sqlite::memory:".to_owned(),
                })
                .await
                .unwrap();
                let repositories = bb_database::create_repository_service(database).await.unwrap();
                let transaction = repositories.repository().begin().await.unwrap();
                let session = NewSession {
                    id: SESSION_ID.to_owned(),
                    session: "{}".to_owned(),
                    expires_at: Utc::now() + TimeDelta::hours(1),
                    user_id: None,
                };
                repositories.session_repository().store(&*transaction, session).await.unwrap();
                transaction.commit().await.unwrap();
            }
            .instrument(request_span())
            .await;

            let log = output.text();
            assert!(!log.contains(SESSION_ID), "RUST_LOG={rule} logged the session ID:\n{log}");
        }
    }

    #[test]
    fn library_warnings_stay_visible() {
        let log = logged("info", || {
            tracing::warn!(target: "axum_session::session_store", "Session data unexpectedly missing");
        });

        assert!(log.contains("Session data unexpectedly missing"), "{log}");
    }

    /// A raised maximum would show spans that a rule like `[sync]=info` hides,
    /// a lowered one would hide BookBoss's messages.
    #[test]
    fn maximum_level_is_the_one_rust_log_asks_for() {
        for (rule, level) in [
            ("off", LevelFilter::OFF),
            ("error", LevelFilter::ERROR),
            ("info", LevelFilter::INFO),
            ("[sync]=info", LevelFilter::INFO),
            ("info,bb_core=debug", LevelFilter::DEBUG),
            ("trace", LevelFilter::TRACE),
            ("info,[{request_id}]=trace", LevelFilter::TRACE),
        ] {
            assert_eq!(subscriber(rule).0.max_level_hint(), Some(level), "RUST_LOG={rule}");
        }
    }
}
