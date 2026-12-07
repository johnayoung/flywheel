use super::{ApiJson, ApiQuery, AppState, error_response};
use crate::activity::parse_time;
use crate::config::WriteError;
use crate::digest::{DigestSection, DigestService, valid_id};
use crate::peers::PeerInfo;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

struct Refused(StatusCode, String);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        error_response(self.0, &self.1)
    }
}

fn service(app: &AppState) -> Result<Arc<DigestService>, Refused> {
    app.options.digest.clone().ok_or_else(|| {
        Refused(
            StatusCode::CONFLICT,
            "digests are not available on this hub".to_owned(),
        )
    })
}

fn owner_only(peer: Option<&axum::Extension<PeerInfo>>, what: &str) -> Result<(), Refused> {
    match peer {
        Some(_) => Err(Refused(
            StatusCode::FORBIDDEN,
            format!("{what} is the hub owner's (a peer may only read digests)"),
        )),
        None => Ok(()),
    }
}

fn since_of(raw: Option<&str>) -> Result<Option<chrono::DateTime<chrono::Utc>>, Refused> {
    let now = chrono::Utc::now();
    let since = raw
        .filter(|r| !r.trim().is_empty())
        .map(|r| parse_time(r, now))
        .transpose()
        .map_err(|message| Refused(StatusCode::BAD_REQUEST, format!("since: {message}")))?;
    if let Some(at) = since
        && at > now
    {
        return Err(Refused(
            StatusCode::BAD_REQUEST,
            format!(
                "since: {} is in the future; a digest ends now",
                at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            ),
        ));
    }
    Ok(since)
}

async fn full_view(app: &AppState, digest: Arc<DigestService>) -> Response {
    let config = app.options.config.clone();
    match tokio::task::spawn_blocking(move || {
        let mut view = digest.view();
        view["editable"] = json!(config.is_some());
        if let Some(config) = &config {
            view["rev"] = json!(config.rev());
        }
        view
    })
    .await
    {
        Ok(view) => Json(view).into_response(),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

pub(super) async fn view(State(app): State<AppState>) -> Response {
    match service(&app) {
        Ok(digest) => full_view(&app, digest).await,
        Err(refused) => refused.into_response(),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct SinceQuery {
    since: Option<String>,
}

pub(super) async fn preview(
    State(app): State<AppState>,
    ApiQuery(query): ApiQuery<SinceQuery>,
) -> Response {
    let digest = match service(&app) {
        Ok(digest) => digest,
        Err(refused) => return refused.into_response(),
    };
    let since = match since_of(query.since.as_deref()) {
        Ok(since) => since,
        Err(refused) => return refused.into_response(),
    };
    let hub = Arc::clone(&app.hub);
    match tokio::task::spawn_blocking(move || digest.preview(&hub, since)).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct SendBody {
    since: Option<String>,
}

pub(super) async fn send(
    State(app): State<AppState>,
    peer: Option<axum::Extension<PeerInfo>>,
    ApiJson(body): ApiJson<SendBody>,
) -> Response {
    if let Err(refused) = owner_only(peer.as_ref(), "sending a digest") {
        return refused.into_response();
    }
    let digest = match service(&app) {
        Ok(digest) => digest,
        Err(refused) => return refused.into_response(),
    };
    let since = match since_of(body.since.as_deref()) {
        Ok(since) => since,
        Err(refused) => return refused.into_response(),
    };
    match digest.send_now(&app.hub, since).await {
        Ok(report) => Json(report).into_response(),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub(super) async fn get_one(State(app): State<AppState>, Path(id): Path<String>) -> Response {
    let digest = match service(&app) {
        Ok(digest) => digest,
        Err(refused) => return refused.into_response(),
    };
    if !valid_id(&id) {
        return error_response(StatusCode::BAD_REQUEST, "not a digest id");
    }
    match tokio::task::spawn_blocking(move || digest.get(&id)).await {
        Ok(Some(report)) => Json(report).into_response(),
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            "no such digest (the hub keeps its last 14)",
        ),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfigPatch {
    times: Option<Vec<String>>,
    timezone: Option<String>,
    channels: Option<Vec<String>>,
    quiet_if_empty: Option<bool>,
    rev: Option<u64>,
}

impl ConfigPatch {
    fn apply(self, current: &DigestSection) -> DigestSection {
        let mut next = current.clone();
        if let Some(times) = self.times {
            next.times = Some(times);
        }
        if let Some(zone) = self.timezone {
            next.timezone = Some(zone).filter(|z| !z.trim().is_empty());
        }
        if let Some(channels) = self.channels {
            next.channels = Some(channels);
        }
        if let Some(quiet) = self.quiet_if_empty {
            next.quiet_if_empty = Some(quiet);
        }
        next
    }
}

pub(super) async fn put_config(
    State(app): State<AppState>,
    peer: Option<axum::Extension<PeerInfo>>,
    ApiJson(patch): ApiJson<ConfigPatch>,
) -> Response {
    if let Err(refused) = owner_only(peer.as_ref(), "configuring digests") {
        return refused.into_response();
    }
    let Some(config) = app.options.config.clone() else {
        return error_response(
            StatusCode::CONFLICT,
            "this hub runs without a hub.toml watcher",
        );
    };
    let written = {
        let config = Arc::clone(&config);
        let rev = patch.rev;
        tokio::task::spawn_blocking(move || {
            config.write_digest(rev, |current| patch.apply(current))
        })
        .await
    };
    match written {
        Ok(Ok(())) => {
            app.hub
                .emit(crate::hub::HubEvent::Config { rev: config.rev() });
            match service(&app) {
                Ok(digest) => full_view(&app, digest).await,
                Err(refused) => refused.into_response(),
            }
        }
        Ok(Err(WriteError::Stale(rev))) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "hub.toml changed since this was read; re-read it and apply again",
                "stale": true,
                "rev": rev,
            })),
        )
            .into_response(),
        Ok(Err(WriteError::Invalid(errors))) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": errors.first().cloned().unwrap_or_default(), "errors": errors })),
        )
            .into_response(),
        Ok(Err(WriteError::Conflict(message))) => error_response(StatusCode::CONFLICT, &message),
        Err(e) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}
