//! Binary entry point for the central server. Configuration via environment
//! variables plus an optional TOML config file on the data volume (see
//! docs/sync.md for the deployment runbook):
//!
//! | var               | default                 | meaning                       |
//! |-------------------|-------------------------|-------------------------------|
//! | `ACTIVITY_PORT`   | `8080`                  | bind port on `0.0.0.0`        |
//! | `ACTIVITY_DB`     | `./data/activity.db`    | central SQLite store          |
//! | `ACTIVITY_DATA`   | `./data`                | media root (`$DATA/media`)    |
//! | `ACTIVITY_TOKEN`  | unset                   | require `X-Activity-Token`    |
//! | `ACTIVITY_CONFIG` | `$ACTIVITY_DATA/config.toml` | server config (`[retention]`, `[retention.minio]`, `[timesheet]`) |
//! | `ACTIVITY_QUESTIONS_DIR` | unset | brain `Question/` mount for the Question Cards queue (#160); unset = `/api/questions` answers 503 |
//! | `OPENCLAW_GATEWAY_TOKEN` | unset | bearer token for the question-answer one-shot gateway turn (#161); unset = `/api/questions/answer` answers 503. The value is read into memory only - never logged, never echoed |
//! | `ACTIVITY_GATEWAY_URL` | `http://openclaw-gateway:18789` | gateway base url for the one-shot turn (#161); the dedicated hub-gateway network reaches the gateway under its network-specific alias |
//! | `RUST_LOG`        | `info`                  | log filter for library logs (env_logger) |
//! | `ACTIVITY_MINIO_ACCESS_KEY` | unset         | MinIO tier access key (#39)   |
//! | `ACTIVITY_MINIO_SECRET_KEY` | unset         | MinIO tier secret key (#39)   |
//!
//! Flags: `--version` (print and exit), `--dry-run` (print the retention
//! action plan for the store and exit - nothing is written or deleted,
//! works whether or not retention is enabled).
//!
//! Resident tasks: the retention sweeper (issue #38, `[retention]`), the
//! timesheet frame-analysis worker (issue #43, `[timesheet] enabled`) and
//! the scheduled daily compile (issue #99, `[timesheet] daily_compile`) -
//! the latter compiles yesterday's itinerary draft at startup and then
//! daily at 00:15 hub-local, skipping days that already have drafts.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use chrono::{Local, NaiveDate, NaiveTime};
use refiner_timesheet::WorkerContext;
use server::minio::{self, MinioTier};
use server::retention::{self, RetentionStore};
use server::timesheet::{compile_yesterday_if_missing, DailyCompileOutcome};
use server::{AppState, AuthConfig};

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn main() {
    // `--version`: print and exit (no clap here - these are the only flags).
    // The hub updater's smoke test (issue #32) runs the new image with it
    // before swapping the container.
    if std::env::args().any(|a| a == "--version") {
        println!("activity-server {}", server::VERSION);
        return;
    }
    let dry_run = std::env::args().any(|a| a == "--dry-run");

    let port: u16 = env_or("ACTIVITY_PORT", "8080").parse().unwrap_or_else(|_| {
        eprintln!("ACTIVITY_PORT is not a valid port number, using 8080");
        8080
    });
    let db_path = PathBuf::from(env_or("ACTIVITY_DB", "./data/activity.db"));
    let data_dir = PathBuf::from(env_or("ACTIVITY_DATA", "./data"));

    // Server config: missing file means all defaults (retention disabled,
    // timesheet defaults); an unparsable file must not start the hub (a
    // typo must not silently run with different settings than the owner
    // wrote down). `server_config.timesheet` is the one unified
    // `[timesheet]` section (issues #43/#45/#53): worker, compiler, export
    // and style all read the same struct.
    let config_path = retention::config_path_or_default(&data_dir);
    let server_config = match retention::load_server_config(&config_path) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    if !config_path.exists() {
        println!(
            "no server config at {} - defaults apply (retention disabled)",
            config_path.display()
        );
    }

    let store = RetentionStore::from_media_dir(&data_dir.join("media"));
    if dry_run {
        // Preview only: reads the store, prints the plan, exits.
        print!(
            "{}",
            retention::render_plan(&store, &server_config.retention, Local::now().date_naive())
        );
        return;
    }

    if let Some(parent) = db_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!(
                "failed to create database directory {}: {e}",
                parent.display()
            );
            std::process::exit(1);
        }
    }
    if let Err(e) = std::fs::create_dir_all(data_dir.join("media")) {
        eprintln!(
            "failed to create media root {}: {e}",
            data_dir.join("media").display()
        );
        std::process::exit(1);
    }

    let auth = AuthConfig::detect();
    println!("auth mode: {}", auth.describe());

    // Question Cards seam (issue #160): the brain's Question/ folder,
    // read-only mounted by the hub quadlet. Unset = the queue endpoint
    // answers 503 (loud misconfiguration) instead of an empty queue.
    let questions_dir = std::env::var("ACTIVITY_QUESTIONS_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    match &questions_dir {
        Some(dir) => println!("question cards: serving {dir}", dir = dir.display()),
        None => println!("question cards: disabled (ACTIVITY_QUESTIONS_DIR unset)"),
    }

    // Answer seam (issue #161): the gateway one-shot turn trigger. The
    // token value stays in memory and travels only on the outbound
    // Authorization header - never logged, never echoed. The base url
    // defaults to the container-to-container address; the dedicated
    // hub-gateway network reaches the gateway under a network-specific
    // alias, so `ACTIVITY_GATEWAY_URL` names it there.
    let gateway_token = std::env::var("OPENCLAW_GATEWAY_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    let gateway_base_url = env_or("ACTIVITY_GATEWAY_URL", server::answer::GATEWAY_BASE_URL);
    match &gateway_token {
        Some(_) => println!("question answers: gateway trigger enabled ({gateway_base_url})"),
        None => println!("question answers: disabled (OPENCLAW_GATEWAY_TOKEN unset)"),
    }

    // Library logs (the timesheet worker, issue #43) need a backend:
    // default to info, `RUST_LOG` overrides per env_logger convention.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let state = AppState::open_with_retention(
        &db_path,
        data_dir.join("media"),
        auth,
        server_config.retention.clone(),
        server_config.timesheet.clone(),
    )
    .unwrap_or_else(|e| {
        eprintln!("failed to open central store at {}: {e}", db_path.display());
        std::process::exit(1);
    })
    // Issue #53: the style PUT needs the file path to persist
    // `[timesheet.style]` back into the config the hub started from.
    .with_config_path(config_path)
    // Issue #160: the brain Question/ mount behind /api/questions.
    .with_questions_dir(questions_dir)
    // Issue #161: the gateway one-shot turn behind /api/questions/answer.
    .with_answer_gateway(
        gateway_token.map(|bearer_token| server::answer::GatewayConfig {
            base_url: gateway_base_url,
            bearer_token,
        }),
    );

    // Timesheet frame-analysis worker (issue #43): same SQLite file, its
    // own dedicated connection (issue #70 - analysis passes must never hold
    // the API store's lock), own tokio task, stopped by the same shutdown
    // signal as the HTTP server. A broken vocabulary or store must not take
    // ingestion down - the worker just does not start (fail-soft), loudly.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let worker = if server_config.timesheet.enabled {
        match WorkerContext::build(
            state.media_dir().to_path_buf(),
            state.ts_questions(),
            server_config.timesheet.clone(),
        ) {
            Ok(ctx) => match activity_core::Db::open_db(&db_path) {
                Ok(worker_db) => {
                    println!(
                        "timesheet worker: enabled (mode {:?}, max/hour {}, lemonade {} model {})",
                        server_config.timesheet.sampling_mode,
                        server_config.timesheet.max_per_hour,
                        server_config.timesheet.lemonade_base_url,
                        server_config.timesheet.lemonade_model
                    );
                    Some((worker_db, ctx, shutdown_rx))
                }
                Err(e) => {
                    println!("timesheet worker: NOT started (worker store open failed: {e})");
                    None
                }
            },
            Err(e) => {
                println!("timesheet worker: NOT started ({e})");
                None
            }
        }
    } else {
        println!("timesheet worker: disabled ([timesheet] enabled = false)");
        None
    };

    let app = server::build_router(state.clone());

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async move {
        // Retention sweeper (issue #38): one idempotent pass at startup,
        // then a daily tick. Disabled by default; nothing is scheduled
        // until the owner opts in via the config file.
        if server_config.retention.enabled {
            let move_note = if server_config.retention.minio.enabled {
                format!(
                    ", minio tier s3://{} ({})",
                    server_config.retention.minio.bucket, server_config.retention.minio.endpoint
                )
            } else {
                String::new()
            };
            println!(
                "retention: enabled (hot_days {}, bundle monthly{move_note}) - daily sweeper scheduled",
                server_config.retention.hot_days
            );
            tokio::spawn(retention_tick(store, server_config.retention));
        } else {
            println!("retention: disabled - raw media is never bundled or deleted");
        }

        // Scheduled daily compile (issue #99): compile yesterday through
        // the manual draft-compile path once now, then daily at 00:15
        // hub-local. On by default; a day that already has drafts is never
        // touched, a failed pass retries on the next tick.
        if server_config.timesheet.daily_compile {
            println!(
                "timesheet daily compile: enabled - compiling yesterday at startup, \
                 then daily at 00:15 (hub-local)"
            );
            tokio::spawn(daily_compile_tick(state.clone()));
        } else {
            println!("timesheet daily compile: disabled ([timesheet] daily_compile = false)");
        }

        let addr = SocketAddr::from(([0, 0, 0, 0], port));
        let listener = tokio::net::TcpListener::bind(addr)
            .await
            .unwrap_or_else(|e| {
                eprintln!("failed to bind {addr}: {e}");
                std::process::exit(1);
            });
        println!(
            "activity-daemon central hub listening on http://{addr} (version {})",
            server::VERSION
        );
        if let Some((worker_db, worker_ctx, shutdown_rx)) = worker {
            tokio::spawn(refiner_timesheet::run_worker(
                worker_db,
                worker_ctx,
                shutdown_rx,
            ));
        }
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            // release the timesheet worker too (issue #43)
            let _ = shutdown_tx.send(true);
        })
        .await
        .expect("server error");
    });
}

/// Daily retention sweeper: run one pass now (blocking fs work on the
/// blocking pool), log the outcome, then wait 24 h. Each pass is
/// idempotent and crash-safe; failures keep the raw files and retry on
/// the next tick. When the MinIO tier is configured (issue #39), a move
/// pass follows the bundling pass: verified bundles upload to the
/// permanent tier, the round trip verifies, and only then is the hub
/// copy removed. Upload failures keep the hub-local bundle and retry on
/// the next tick.
async fn retention_tick(store: RetentionStore, cfg: retention::RetentionConfig) {
    loop {
        let report = tokio::task::spawn_blocking({
            let store = store.clone();
            let cfg = cfg.clone();
            move || retention::run_pass(&store, &cfg, Local::now().date_naive())
        })
        .await
        .unwrap_or_else(|e| {
            eprintln!("retention: pass task failed: {e}");
            Default::default()
        });
        for line in report.log_lines() {
            println!("{line}");
        }

        // MinIO permanent tier (issue #39): stage 2 of the same tick.
        if cfg.minio.enabled {
            match MinioTier::from_config(&cfg.minio) {
                Ok(tier) => {
                    let report =
                        minio::move_pass(&store, &cfg, &tier, Local::now().date_naive()).await;
                    for line in report.log_lines() {
                        println!("{line}");
                    }
                }
                Err(reason) => {
                    // Missing/misconfigured credentials: nothing moves, the
                    // hub-local bundles stay (fail-safe) and the tick
                    // retries tomorrow.
                    println!("{reason} - bundles stay hub-local this tick");
                }
            }
        }

        tokio::time::sleep(Duration::from_secs(24 * 60 * 60)).await;
    }
}

/// Scheduled daily compile (issue #99): one catch-up pass at startup
/// (yesterday only - backfill is pilot issue #49's job), then every day at
/// 00:15 hub-local. Each pass runs the manual draft-compile path
/// (`compile_yesterday_if_missing`) and only fills a day that has no
/// drafts; regeneration stays the manual `POST /api/timesheet/draft`.
/// Fail-soft: a failed pass is logged and the next tick retries - the
/// task never crashes the server.
async fn daily_compile_tick(state: AppState) {
    run_daily_compile_pass(&state, Local::now().date_naive()).await;
    loop {
        tokio::time::sleep(until_next_daily_tick(Local::now())).await;
        run_daily_compile_pass(&state, Local::now().date_naive()).await;
    }
}

/// One pass of the scheduled compile: compile yesterday (relative to the
/// hub-local `today`) when it has no drafts, and log the outcome.
async fn run_daily_compile_pass(state: &AppState, today: NaiveDate) {
    let yesterday = today.pred_opt();
    let outcome = tokio::task::spawn_blocking({
        let state = state.clone();
        move || compile_yesterday_if_missing(&state, today)
    })
    .await;
    let day_label = yesterday
        .map(|day| day.to_string())
        .unwrap_or_else(|| "yesterday".to_string());
    match outcome {
        Ok(Ok(DailyCompileOutcome::Compiled(drafts))) => {
            println!("timesheet daily compile: {drafts} draft(s) stored for {day_label}");
        }
        Ok(Ok(DailyCompileOutcome::AlreadyHasDrafts)) => {
            println!("timesheet daily compile: {day_label} already has drafts - skipped");
        }
        Ok(Err(e)) => {
            println!("timesheet daily compile: {day_label} failed ({e}) - the next tick retries");
        }
        Err(e) => {
            println!(
                "timesheet daily compile: {day_label} pass task failed ({e}) - the next tick retries"
            );
        }
    }
}

/// Duration until the next 00:15 hub-local tick: today at 00:15 when that
/// wall-clock time is still ahead, otherwise tomorrow's 00:15. Wall-clock
/// arithmetic (the hub zone is fixed-offset; the no-overwrite guard makes
/// an off-by-minutes tick harmless anyway).
fn until_next_daily_tick(now: chrono::DateTime<Local>) -> Duration {
    let tick = NaiveTime::from_hms_opt(0, 15, 0).expect("00:15 is a valid time");
    let mut next = now.date_naive().and_time(tick);
    if next <= now.naive_local() {
        next = now
            .date_naive()
            .succ_opt()
            .expect("every date has a successor")
            .and_time(tick);
    }
    (next - now.naive_local())
        .to_std()
        .expect("the next tick is strictly in the future")
}

/// Resolve when the process is asked to stop: Ctrl+C (SIGINT) everywhere,
/// plus SIGTERM on unix - `podman stop` sends SIGTERM, so the hub update
/// swap (issue #32) drains in-flight requests gracefully instead of
/// running into the runtime's SIGKILL timeout.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("cannot install the SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// SIGTERM must resolve the shutdown future (the podman stop path).
    #[tokio::test]
    async fn sigterm_resolves_the_shutdown_signal() {
        use std::process::Command;
        use std::time::Duration;
        tokio::spawn(async {
            let pid = std::process::id().to_string();
            let _ = Command::new("kill").args(["-TERM", &pid]).status();
        });
        tokio::time::timeout(Duration::from_secs(10), shutdown_signal())
            .await
            .expect("SIGTERM must resolve the shutdown future within 10 s");
    }
}

/// Tick-scheduling math of the daily compile (issue #99) - cross-platform,
/// no store needed: the clock is injected as the `now` parameter.
#[cfg(test)]
mod daily_compile_tests {
    use super::*;
    use chrono::TimeZone;

    /// Hub-local instant on `day` at `hour:min` (the same local-offset
    /// convention as the timesheet tests, so the assertions hold on any
    /// test box's timezone).
    fn local_at(day: &str, hour: u32, min: u32) -> chrono::DateTime<Local> {
        let date = NaiveDate::parse_from_str(day, "%Y-%m-%d").expect("fixture day");
        Local
            .from_local_datetime(&date.and_hms_opt(hour, min, 0).expect("valid time"))
            .earliest()
            .expect("local time resolves")
    }

    #[test]
    fn next_tick_is_0015_today_when_still_ahead() {
        let now = local_at("2026-11-06", 0, 0);
        assert_eq!(until_next_daily_tick(now), Duration::from_secs(15 * 60));
        let now = local_at("2026-11-06", 0, 14);
        assert_eq!(until_next_daily_tick(now), Duration::from_secs(60));
    }

    #[test]
    fn next_tick_at_exactly_0015_targets_tomorrow() {
        let now = local_at("2026-11-06", 0, 15);
        assert_eq!(
            until_next_daily_tick(now),
            Duration::from_secs(24 * 60 * 60)
        );
    }

    #[test]
    fn next_tick_after_0015_targets_tomorrow() {
        let now = local_at("2026-11-06", 12, 0);
        assert_eq!(
            until_next_daily_tick(now),
            Duration::from_secs(12 * 3600 + 15 * 60)
        );
        let now = local_at("2026-11-06", 23, 59);
        assert_eq!(until_next_daily_tick(now), Duration::from_secs(16 * 60));
    }
}
