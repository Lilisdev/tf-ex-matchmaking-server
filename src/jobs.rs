use std::sync::Arc;

use tokio::time::{self, Duration};

use crate::{
    constants::{
        CONNECTIVITY_TICK_INTERVAL, COOP_BOT_TICK_INTERVAL, PURGE_JOB_INTERVAL, QUICK_PLAY_TICK_INTERVAL,
        REPORTS_PURGE_INTERVAL, REPORTS_RETENTION_SECS,
    },
    state::AppState,
};

async fn purge(state: Arc<AppState>) {
    let mut interval = time::interval(Duration::from_secs(PURGE_JOB_INTERVAL));
    loop {
        interval.tick().await;
        state.away_tick().await;
        state.purge_stale_match_reports().await;
        state.identity_keys().flush();
    }
}

async fn quick_play(state: Arc<AppState>) {
    let mut interval = time::interval(Duration::from_secs(QUICK_PLAY_TICK_INTERVAL));
    loop {
        interval.tick().await;
        state.quick_play_tick().await;
    }
}

async fn connectivity(state: Arc<AppState>) {
    let mut interval = time::interval(Duration::from_secs(CONNECTIVITY_TICK_INTERVAL));
    loop {
        interval.tick().await;
        state.connectivity_tick().await;
    }
}

async fn coop_bot(state: Arc<AppState>) {
    let mut interval = time::interval(Duration::from_secs(COOP_BOT_TICK_INTERVAL));
    loop {
        interval.tick().await;
        state.coop_bot_tick().await;
    }
}

async fn purge_reports(state: Arc<AppState>) {
    let mut interval = time::interval(Duration::from_secs(REPORTS_PURGE_INTERVAL));
    loop {
        interval.tick().await;

        if let Some(reports) = state.reports() {
            let max_age = Duration::from_secs(REPORTS_RETENTION_SECS);

            match tokio::task::spawn_blocking(move || reports.purge_older_than(max_age)).await {
                Ok(Ok(removed)) if removed > 0 => {
                    tracing::info!("Removed {} expired report(s)", removed)
                }
                Ok(Err(err)) => tracing::warn!("Report purge failed: {}", err),
                _ => {}
            }
        }
    }
}

pub async fn spawn_jobs(state: Arc<AppState>) {
    let ranking = state.ranking();

    tokio::select! {
        _ = (purge(state.clone())) => {
        },
        _ = (quick_play(state.clone())) => {
        },
        _ = (ranking.run_jobs(state.clone())) => {
        },
        _ = (connectivity(state.clone())) => {
        },
        _ = (coop_bot(state.clone())) => {
        },
        _ = (purge_reports(state.clone())) => {
        }
    }
}
