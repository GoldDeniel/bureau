//! HTTP API + the single-page board UI.
use crate::db::{self, AgentPatch, Db, STATUSES};
use crate::dispatch;
use crate::fsbrowse;
use crate::live;
use crate::picker;
use crate::provider_fetch;
use crate::providers;
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub dispatching: Arc<AtomicBool>,
    pub max_parallel: usize,
    /// Most sub-tickets a manager may create from one ticket.
    pub max_subtasks: usize,
    /// When set, every /api route except health requires this token.
    pub token: Option<String>,
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn router(state: AppState) -> Router {
    let auth_state = state.clone();
    Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/api/health", get(health))
        .route("/api/state", get(snapshot))
        .route("/api/divisions", get(list_divisions).post(create_division))
        .route(
            "/api/divisions/{slug}/pause",
            post(pause_division).delete(resume_division),
        )
        .route(
            "/api/divisions/{slug}",
            patch(patch_division).delete(delete_division),
        )
        .route("/api/agents", get(list_agents).post(create_agent))
        .route(
            "/api/agents/{slug}/models",
            get(get_agent_models).put(put_agent_models),
        )
        .route(
            "/api/agents/{slug}",
            patch(patch_agent).delete(delete_agent),
        )
        .route("/api/tickets", get(list_tickets).post(create_ticket))
        .route("/api/tickets/{key}", get(get_ticket).patch(patch_ticket))
        .route("/api/tickets/{key}/comment", post(add_comment))
        .route("/api/tickets/{key}/log", get(ticket_log))
        .route("/api/tickets/{key}/assign", post(assign_ticket))
        .route("/api/tickets/{key}/claim", post(claim_ticket))
        .route("/api/events", get(list_events))
        .route("/api/providers", get(list_providers).post(create_provider))
        .route(
            "/api/providers/{slug}",
            patch(update_provider).delete(delete_provider),
        )
        .route("/api/providers/{slug}/key", post(set_provider_key))
        .route("/api/providers/{slug}/refresh", post(refresh_provider))
        .route("/api/dispatch", get(dispatch_status))
        .route("/api/dispatch/tick", post(run_tick))
        .route("/api/pick-directory", post(pick_directory))
        .route("/api/fs/list", get(list_directory))
        .route("/api/fs/places", get(list_places))
        .fallback(|| async { (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))) })
        .layer(axum::middleware::from_fn_with_state(
            auth_state,
            require_token,
        ))
        .with_state(state)
}

fn token_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn query_token(query: &str) -> Option<&str> {
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix("token="))
}

fn cookie_token(cookie: &str) -> Option<&str> {
    cookie
        .split(';')
        .find_map(|part| part.trim().strip_prefix("bureau_token="))
}

async fn require_token(
    State(st): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(expected) = st.token.as_deref() else {
        return next.run(req).await;
    };
    let path = req.uri().path();
    // The board itself is public so it can ask for the token; health stays open for probes.
    if matches!(path, "/" | "/health" | "/api/health") {
        return next.run(req).await;
    }
    let header = req
        .headers()
        .get("x-bureau-token")
        .and_then(|v| v.to_str().ok());
    let bearer = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let cookie = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(cookie_token);
    let query = req.uri().query().and_then(query_token);

    if [header, bearer, cookie, query]
        .into_iter()
        .flatten()
        .any(|t| token_eq(t, expected))
    {
        next.run(req).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "a Bureau access token is required", "code": "token_required"})),
        )
            .into_response()
    }
}

async fn index() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        include_str!("../assets/index.html"),
    )
        .into_response()
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "name": "bureau", "version": VERSION }))
}

// ---------------------------------------------------------------- errors

pub struct ApiError(anyhow::Error);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let msg = format!("{:#}", self.0);
        let code = if msg.contains("not found") {
            StatusCode::NOT_FOUND
        } else {
            StatusCode::BAD_REQUEST
        };
        (code, Json(json!({ "error": msg }))).into_response()
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        ApiError(e.into())
    }
}

macro_rules! ticket_or_404 {
    ($conn:expr, $key:expr) => {
        db::ticket_by_ref(&$conn, &$key)?
            .ok_or_else(|| ApiError(anyhow::anyhow!("ticket {} not found", $key)))?
    };
}

// ---------------------------------------------------------------- state

#[derive(Serialize)]
struct Stats {
    divisions: usize,
    agents: usize,
    tickets: i64,
    open: i64,
    needs_review: i64,
    running: i64,
}

async fn snapshot(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let (divisions, agents, tickets, events, latest, rung, failures, ladders) = {
        let conn = st.db.lock().unwrap();
        (
            db::divisions(&conn)?,
            db::agents(&conn, None)?,
            db::tickets(&conn, None, None, 1000)?,
            db::events(&conn, 40)?,
            // One attempt per ticket is enough to label a card; the full list
            // comes from GET /api/tickets/{key} when the drawer opens.
            db::latest_attempts(&conn)?,
            // ...and the rung the latest run landed on, so every card can name
            // the provider/model that is (or was last) working the ticket.
            db::last_rung(&conn)?,
            db::failure_counts(&conn)?,
            db::all_agent_models(&conn)?,
        )
    };
    let failure_totals: serde_json::Map<String, Value> = failures
        .into_iter()
        .map(|(kind, n)| (kind, json!(n)))
        .collect();
    let stats = Stats {
        divisions: divisions.len(),
        agents: agents.len(),
        tickets: tickets.len() as i64,
        open: tickets
            .iter()
            .filter(|t| !matches!(t.status.as_str(), "done" | "failed"))
            .count() as i64,
        needs_review: tickets.iter().filter(|t| t.status == "review").count() as i64,
        running: agents.iter().filter(|a| a.status == "running").count() as i64,
    };
    // What is actually running right now: the agent CLIs we spawned, plus any
    // subagents/helpers they spawned themselves.
    let procs = live::processes();
    let running: Vec<Value> = tickets
        .iter()
        .filter(|t| t.status == "in_progress")
        .map(|t| {
            let kids = live::matching_under(&procs, std::process::id() as i32, &t.ref_);
            let role = agents
                .iter()
                .find(|a| Some(&a.slug) == t.assignee_slug.as_ref())
                .map(|a| a.role.clone())
                .unwrap_or_else(|| "worker".to_string());
            json!({
                "id": t.id,
                "ref": t.ref_,
                "title": t.title,
                "agent": t.assignee_slug.clone(),
                "role": role,
                "started_at": t.updated_at,
                "procs": kids,
            })
        })
        .collect();

    Ok(Json(json!({
        "version": VERSION,
        "pid": std::process::id(),
        // Whether this machine can show a native folder dialog. The board only
        // offers "Browse…" when it can — a picker is Linux-only, and a button
        // that silently fails on Windows is worse than no button.
        "can_pick_directory": picker::available(),
        "divisions": divisions,
        "agents": agents,
        "tickets": tickets,
        "events": events,
        "live": running,
        "stats": stats,
        // ticket_id -> its most recent classified failure
        "attempts": latest,
        // ticket_id -> the provider/model its latest run used
        "rungs": rung,
        // failure kind -> number of distinct tickets affected
        "failure_totals": failure_totals,
        // agent_id -> ordered fallback ladder
        "ladders": ladders,
        "failure_kinds": [
            "rate_limit", "quota", "auth", "provider_down", "content_safety",
            "timeout", "tooling", "model_output", "unknown"
        ],
        "statuses": STATUSES,
        "adapters": ["demo", "ollama", "hermes", "opencode", "shell", "echo"],
        "dispatching": st.dispatching.load(Ordering::SeqCst),
    })))
}

// ---------------------------------------------------------------- divisions

async fn list_divisions(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    Ok(Json(json!({ "divisions": db::divisions(&conn)? })))
}

#[derive(Deserialize)]
struct NewDivision {
    slug: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    project_path: String,
}

async fn create_division(
    State(st): State<AppState>,
    Json(body): Json<NewDivision>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    let id = db::create_division(
        &conn,
        &body.slug,
        &body.name,
        &body.description,
        &body.project_path,
    )?;
    Ok(Json(
        json!({ "id": id, "division": db::division_by_id(&conn, id)? }),
    ))
}

/// Pause: no new triage, no new worker claims; in-flight tickets finish.
async fn pause_division(
    State(st): State<AppState>,
    Path(slug): Path<String>,
) -> Result<Json<Value>, ApiError> {
    set_paused(&st, &slug, true)
}

/// Rename a division, edit its description, or repoint it at another project
/// directory. The slug is left alone: it is the handle in URLs and the CLI.
async fn patch_division(
    State(st): State<AppState>,
    Path(slug): Path<String>,
    Json(body): Json<PatchDivision>,
) -> Result<Json<Value>, ApiError> {
    if let Some(name) = &body.name
        && name.trim().is_empty()
    {
        return Err(anyhow::anyhow!("name cannot be empty").into());
    }
    let conn = st.db.lock().unwrap();
    let changed = db::update_division(
        &conn,
        &slug,
        body.name.as_deref().map(str::trim),
        body.description.as_deref(),
        body.project_path.as_deref().map(str::trim),
    )?;
    if changed == 0 && body.name.is_none() && body.description.is_none() && body.project_path.is_none()
    {
        return Err(anyhow::anyhow!("division '{slug}' not found").into());
    }
    let division = db::divisions(&conn)?.into_iter().find(|d| d.slug == slug);
    let division = division.ok_or_else(|| anyhow::anyhow!("division '{slug}' not found"))?;
    Ok(Json(json!({ "division": division })))
}

#[derive(Deserialize)]
struct PatchDivision {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    project_path: Option<String>,
}

/// Delete a division and every ticket filed under it.
///
/// Deliberately not a soft delete: the caller asked for the project to be gone
/// from the board. The response says how much went, so a mistaken `curl` is at
/// least visible, and `?confirm=<slug>` must match — an unconfirmed request is
/// refused rather than silently nuking a project.
async fn delete_division(
    State(st): State<AppState>,
    Path(slug): Path<String>,
    Query(q): Query<DeleteDivisionQuery>,
) -> Result<Json<Value>, ApiError> {
    if q.confirm.as_deref() != Some(slug.as_str()) {
        return Err(anyhow::anyhow!(
            "refusing to delete division '{slug}' without ?confirm={slug}"
        )
        .into());
    }
    let conn = st.db.lock().unwrap();
    let (tickets, agents) = db::delete_division(&conn, &slug)?;
    db::add_event(
        &conn,
        "division",
        None,
        None,
        &format!(
            "deleted division {slug}: {tickets} ticket(s), {agents} agent(s)"
        ),
    )?;
    Ok(Json(json!({ "deleted": slug, "tickets": tickets, "agents": agents })))
}

#[derive(Deserialize)]
struct DeleteDivisionQuery {
    #[serde(default)]
    confirm: Option<String>,
}

/// Ask the desktop for a directory, so "project path" can be picked instead of
/// typed. Returns `{"path": null}` when the human cancels — that is an answer,
/// not an error.
///
/// The dialog blocks on a human, so it runs on a blocking thread: holding the
/// async runtime for the length of a folder browse would stall every other
/// request the board makes.
async fn pick_directory(Json(body): Json<PickDirectory>) -> Result<Json<Value>, ApiError> {
    if !picker::available() {
        return Err(anyhow::anyhow!(
            "no directory picker on this machine (install kdialog, zenity or yad)"
        )
        .into());
    }
    let start = body.start;
    let parent = body.parent;
    let picked =
        tokio::task::spawn_blocking(move || picker::pick_directory(start.as_deref(), parent.as_deref()))
            .await
            .map_err(|e| anyhow::anyhow!("the picker task failed: {e}"))??;
    Ok(Json(json!({ "path": picked })))
}

#[derive(Deserialize)]
struct PickDirectory {
    #[serde(default)]
    start: Option<String>,
    /// The browser window's `xdg-foreign` handle, e.g. `wayland:abc…`.
    ///
    /// Without it the portal has no parent to be modal to, so KDE renders the
    /// chooser detached: it will not stay above the browser and reads as a
    /// stray window. The board exports this via `getWaylandSurface()`-style
    /// handle passing before calling us.
    #[serde(default)]
    parent: Option<String>,
}

/// List a directory so the board can show its own folder picker.
///
/// This is the primary path: a page cannot read absolute paths, and the native
/// portal chooser cannot be raised over the browser from Firefox. Returning a
/// listing keeps the picker inside the page, where it is always on top and
/// behaves the same on every OS.
async fn list_directory(
    Query(q): Query<ListDirectoryQuery>,
) -> Result<Json<Value>, ApiError> {
    let path = q.path.unwrap_or_default();
    let listing = tokio::task::spawn_blocking(move || fsbrowse::list(&path))
        .await
        .map_err(|e| anyhow::anyhow!("the listing task failed: {e}"))??;
    Ok(Json(json!({ "listing": listing })))
}

/// The shortcuts shown at the top of the picker.
async fn list_places() -> Json<Value> {
    Json(json!({ "places": fsbrowse::places() }))
}

#[derive(Deserialize)]
struct ListDirectoryQuery {
    #[serde(default)]
    path: Option<String>,
}

async fn resume_division(
    State(st): State<AppState>,
    Path(slug): Path<String>,
) -> Result<Json<Value>, ApiError> {
    set_paused(&st, &slug, false)
}

fn set_paused(st: &AppState, slug: &str, paused: bool) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    if db::set_division_paused(&conn, slug, paused)? == 0 {
        return Err(ApiError(anyhow::anyhow!("division '{slug}' not found")));
    }
    let division = db::divisions(&conn)?
        .into_iter()
        .find(|d| d.slug == slug);
    Ok(Json(json!({ "division": division })))
}

// ---------------------------------------------------------------- providers

/// Every provider the model picker is fed from. Never includes a key: the
/// response carries `key_state` (`none`/`missing`/`set`) and nothing else about
/// the credential.
async fn list_providers(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    Ok(Json(json!({ "providers": providers::list(&conn)? })))
}

async fn create_provider(
    State(st): State<AppState>,
    Json(input): Json<providers::ProviderInput>,
) -> Result<Json<Value>, ApiError> {
    if input.slug.trim().is_empty() {
        return Err(ApiError::from(anyhow::anyhow!("a provider needs a slug")));
    }
    let created = {
        let conn = st.db.lock().unwrap();
        providers::create(&conn, &input)?
    };
    // Populate the model list right away so the dropdown is usable without a
    // second action. A provider that cannot be reached is still created: the
    // error is reported, the row is kept.
    let (fetched, error) = refresh_provider_models(&st, &created.slug).await;
    Ok(Json(json!({
        "provider": fetched.unwrap_or(created),
        "refresh_error": error,
    })))
}

async fn update_provider(
    State(st): State<AppState>,
    Path(slug): Path<String>,
    Json(input): Json<providers::ProviderUpdate>,
) -> Result<Json<Value>, ApiError> {
    {
        let conn = st.db.lock().unwrap();
        let Some(existing) = providers::get(&conn, &slug)? else {
            return Err(ApiError::from(anyhow::anyhow!("provider not found: {slug}")));
        };
        if let Some(kind) = input.kind.as_deref()
            && providers::ProviderKind::parse(kind).is_err()
        {
            return Err(ApiError::from(anyhow::anyhow!("unknown provider kind: {kind}")));
        }
        // Replace the key only when the caller actually sent one; an absent field
        // must not silently wipe a stored credential.
        if let Some(key) = input.api_key.as_deref() {
            providers::set_key(&conn, &slug, Some(key))?;
        }
        conn.execute(
            "UPDATE providers SET name=?1, kind=?2, base_url=?3, adapter=?4, label=?5, enabled=?6 \
             WHERE slug=?7",
            rusqlite::params![
                input.name.as_deref().unwrap_or(&existing.name).trim(),
                input.kind.as_deref().unwrap_or(&existing.kind),
                input.base_url.as_deref().unwrap_or(&existing.base_url).trim(),
                input.adapter.as_deref().unwrap_or(&existing.adapter).trim(),
                input.label.as_deref().unwrap_or(&existing.label).trim(),
                input.enabled.unwrap_or(existing.enabled) as i64,
                slug
            ],
        )?;
    }
    let (fetched, error) = refresh_provider_models(&st, &slug).await;
    Ok(Json(json!({ "provider": fetched, "refresh_error": error })))
}

async fn set_provider_key(
    State(st): State<AppState>,
    Path(slug): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let key = body.get("api_key").and_then(|v| v.as_str());
    {
        let conn = st.db.lock().unwrap();
        if providers::get(&conn, &slug)?.is_none() {
            return Err(ApiError::from(anyhow::anyhow!("provider not found: {slug}")));
        }
        // An empty string clears the key; a non-empty value replaces it.
        providers::set_key(&conn, &slug, key.filter(|k| !k.trim().is_empty()))?;
    }
    let conn = st.db.lock().unwrap();
    Ok(Json(json!({ "provider": providers::get(&conn, &slug)? })))
}

async fn delete_provider(
    State(st): State<AppState>,
    Path(slug): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    // Refuses while an agent ladder references the slug, and names the agents.
    providers::delete(&conn, &slug)?;
    Ok(Json(json!({ "deleted": slug })))
}

/// Fetch a provider's models live and cache them. A failed fetch keeps the
/// previous cache and reports why, rather than blanking a working dropdown.
async fn refresh_provider(State(st): State<AppState>, Path(slug): Path<String>) -> Result<Json<Value>, ApiError> {
    let (provider, error) = refresh_provider_models(&st, &slug).await;
    match provider {
        Some(p) => Ok(Json(json!({ "provider": p, "refresh_error": error }))),
        None => Err(ApiError::from(anyhow::anyhow!("provider not found: {slug}"))),
    }
}

/// Shared refresh used by create, update and the explicit refresh button.
async fn refresh_provider_models(
    st: &AppState,
    slug: &str,
) -> (Option<providers::Provider>, Option<String>) {
    let (provider, key) = {
        let conn = st.db.lock().unwrap();
        let Ok(Some(p)) = providers::get(&conn, slug) else {
            return (None, Some(format!("provider not found: {slug}")));
        };
        if !p.enabled {
            return (Some(p), None);
        }
        let key = match providers::plaintext_key(&conn, slug) {
            Ok(k) => k,
            Err(e) => return (Some(p), Some(format!("{e:#}"))),
        };
        (p, key)
    };

    let p = provider.clone();
    let key_for_task = key.clone();
    let fetched = tokio::task::spawn_blocking(move || {
        provider_fetch::fetch_models(&p, key_for_task.as_deref())
    })
    .await;

    let result = match fetched {
        Ok(Ok(models)) => {
            let conn = st.db.lock().unwrap();
            if let Err(e) = providers::store_models(&conn, slug, &models) {
                Err(anyhow::anyhow!("{e:#}"))
            } else {
                Ok(())
            }
        }
        Ok(Err(e)) => Err(e),
        Err(e) => Err(anyhow::anyhow!("model fetch panicked: {e}")),
    };

    let conn = st.db.lock().unwrap();
    let out = providers::get(&conn, slug).ok().flatten();
    (out, result.err().map(|e| format!("{e:#}")))
}

// ---------------------------------------------------------------- agents

async fn list_agents(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    Ok(Json(json!({ "agents": db::agents(&conn, None)? })))
}

#[derive(Deserialize)]
struct NewAgent {
    slug: String,
    name: String,
    #[serde(default = "default_role")]
    role: String,
    division: String,
    #[serde(default = "default_adapter")]
    adapter: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    system_hint: String,
}

fn default_role() -> String {
    "worker".into()
}
fn default_adapter() -> String {
    "demo".into()
}

async fn create_agent(
    State(st): State<AppState>,
    Json(body): Json<NewAgent>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    let division = db::division_by_slug(&conn, &body.division)?
        .ok_or_else(|| anyhow::anyhow!("division {} not found", body.division))?;
    let id = db::create_agent(
        &conn,
        &body.slug,
        &body.name,
        if body.role == "manager" {
            "manager"
        } else {
            "worker"
        },
        Some(division.id),
        &body.adapter,
        &body.model,
        &body.system_hint,
    )?;
    Ok(Json(
        json!({ "id": id, "agent": db::agent_by_slug(&conn, &body.slug)? }),
    ))
}

async fn patch_agent(
    State(st): State<AppState>,
    Path(slug): Path<String>,
    Json(patch): Json<AgentPatch>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    if db::agent_by_slug(&conn, &slug)?.is_none() {
        return Err(anyhow::anyhow!("agent {} not found", slug).into());
    }
    db::update_agent(&conn, &slug, &patch)?;
    Ok(Json(json!({ "agent": db::agent_by_slug(&conn, &slug)? })))
}

/// One rung of an agent's fallback ladder, as submitted by the board.
#[derive(Deserialize)]
struct ModelRung {
    #[serde(default)]
    provider: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    adapter: String,
}

#[derive(Deserialize)]
struct PutModels {
    models: Vec<ModelRung>,
}

async fn get_agent_models(
    State(st): State<AppState>,
    Path(slug): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    let agent = db::agent_by_slug(&conn, &slug)?
        .ok_or_else(|| anyhow::anyhow!("agent {} not found", slug))?;
    Ok(Json(json!({
        "agent": agent.slug,
        "models": db::agent_models(&conn, agent.id)?,
    })))
}

/// Replace an agent's ladder wholesale. Order is priority: index 0 is tried
/// first. An empty list means "no fallbacks — use the agent's own model".
async fn put_agent_models(
    State(st): State<AppState>,
    Path(slug): Path<String>,
    Json(body): Json<PutModels>,
) -> Result<Json<Value>, ApiError> {
    let mut conn = st.db.lock().unwrap();
    let agent = db::agent_by_slug(&conn, &slug)?
        .ok_or_else(|| anyhow::anyhow!("agent {} not found", slug))?;
    let rungs: Vec<(String, String, String)> = body
        .models
        .iter()
        .map(|r| {
            // ALWAYS derive the provider from the model spec. A caller-supplied
            // provider is not trusted: the dispatcher derives it via
            // rotation::provider_of, so trusting a stored value here would let the
            // column disagree with the value rotation actually uses. The old
            // "keep what was sent" branch is what let a stale/wrong provider
            // survive a ladder save.
            let provider = crate::rotation::provider_of(&r.model).to_string();
            (provider, r.model.clone(), r.adapter.clone())
        })
        .collect();
    db::set_agent_models(&mut conn, agent.id, &rungs)?;
    Ok(Json(json!({
        "agent": agent.slug,
        "models": db::agent_models(&conn, agent.id)?,
    })))
}

#[derive(Deserialize)]
struct DeleteAgentQuery {
    reassign: Option<String>,
}

/// Delete an agent. Its open tickets go to `?reassign=<slug>` or back to
/// triage; comments and events keep their history.
async fn delete_agent(
    State(st): State<AppState>,
    Path(slug): Path<String>,
    Query(q): Query<DeleteAgentQuery>,
) -> Result<Json<Value>, ApiError> {
    let mut conn = st.db.lock().unwrap();
    let agent = db::agent_by_slug(&conn, &slug)?
        .ok_or_else(|| anyhow::anyhow!("agent {} not found", slug))?;
    if agent.status == "running" {
        return Err(
            anyhow::anyhow!("agent {} is running; wait for it to finish first", slug).into(),
        );
    }
    let reassign_to = match q.reassign.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(target) => {
            let target_agent = db::agent_by_slug(&conn, target)?
                .ok_or_else(|| anyhow::anyhow!("agent {} not found", target))?;
            if target_agent.id == agent.id {
                return Err(anyhow::anyhow!("cannot reassign {}'s tickets to itself", slug).into());
            }
            if target_agent.role != "worker" {
                return Err(anyhow::anyhow!(
                    "agent {} is a manager and cannot own tickets",
                    target
                )
                .into());
            }
            if target_agent.division_id != agent.division_id {
                return Err(anyhow::anyhow!(
                    "agent {} is not in the same division as {}",
                    target,
                    slug
                )
                .into());
            }
            Some(target_agent.id)
        }
        None => None,
    };
    let tx = conn.transaction()?;
    let reassigned = db::release_agent_tickets(&tx, agent.id, reassign_to)?;
    db::delete_agent(&tx, &slug)?;
    tx.commit()?;
    Ok(Json(json!({ "deleted": slug, "reassigned": reassigned })))
}

// ---------------------------------------------------------------- tickets

#[derive(Deserialize)]
struct TicketQuery {
    division: Option<String>,
    status: Option<String>,
    limit: Option<i64>,
}

async fn list_tickets(
    State(st): State<AppState>,
    Query(q): Query<TicketQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    let division_id = match q.division.as_deref() {
        Some(slug) => Some(
            db::division_by_slug(&conn, slug)?
                .ok_or_else(|| anyhow::anyhow!("division {} not found", slug))?
                .id,
        ),
        None => None,
    };
    let tickets = db::tickets(
        &conn,
        division_id,
        q.status.as_deref(),
        q.limit.unwrap_or(500),
    )?;
    Ok(Json(json!({ "tickets": tickets, "count": tickets.len() })))
}

#[derive(Deserialize)]
struct NewTicket {
    title: String,
    #[serde(default)]
    body: String,
    division: String,
    #[serde(default = "default_priority")]
    priority: i64,
    #[serde(default)]
    assignee: Option<String>,
    #[serde(default)]
    parent: Option<String>,
    #[serde(default)]
    created_by: Option<String>,
}

fn default_priority() -> i64 {
    2
}

async fn create_ticket(
    State(st): State<AppState>,
    Json(body): Json<NewTicket>,
) -> Result<Json<Value>, ApiError> {
    if body.title.trim().is_empty() {
        return Err(anyhow::anyhow!("title is required").into());
    }
    let conn = st.db.lock().unwrap();
    let division = db::division_by_slug(&conn, &body.division)?
        .ok_or_else(|| anyhow::anyhow!("division {} not found", body.division))?;
    let (assignee, handed_to) = match &body.assignee {
        Some(slug) if !slug.is_empty() => {
            let agent = db::agent_by_slug(&conn, slug)?
                .ok_or_else(|| anyhow::anyhow!("agent {} not found", slug))?;
            if agent.role == "manager" {
                // A manager is a triager, not a worker: assigning to one means
                // "let this manager break it down", so keep it unassigned.
                (None, Some(agent.slug))
            } else {
                (Some(agent.id), None)
            }
        }
        _ => (None, None),
    };
    let parent_id = match &body.parent {
        Some(p) if !p.is_empty() => Some(ticket_or_404!(conn, p.clone()).id),
        _ => None,
    };
    let status = if assignee.is_some() { "queued" } else { "new" };
    let ticket = db::create_ticket(
        &conn,
        division.id,
        parent_id,
        body.title.trim(),
        &body.body,
        body.priority,
        assignee,
        body.created_by.as_deref().unwrap_or("human"),
        status,
    )?;
    db::add_event(
        &conn,
        "created",
        Some(ticket.id),
        None,
        &format!(
            "{} opened {}",
            body.created_by.as_deref().unwrap_or("human"),
            ticket.ref_
        ),
    )?;
    if let Some(manager) = &handed_to {
        db::add_event(
            &conn,
            "assign",
            Some(ticket.id),
            None,
            &format!("{} handed to manager {} for triage", ticket.ref_, manager),
        )?;
    }
    if let Some(p) = parent_id {
        db::rollup_parent(&conn, ticket.id).ok();
        let _ = p;
    }
    Ok(Json(json!({ "ticket": ticket })))
}

async fn get_ticket(
    State(st): State<AppState>,
    Path(key): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    let ticket = ticket_or_404!(conn, key);
    let comments = db::comments(&conn, ticket.id)?;
    // Why this ticket failed, newest first. The board shows the kind as a tag
    // and the detail as the one line that explained it.
    let attempts = db::attempts_for(&conn, ticket.id, 50)?;
    Ok(Json(json!({
        "ticket": ticket,
        "comments": comments,
        "attempts": attempts,
    })))
}

#[derive(Deserialize)]
struct TicketPatch {
    status: Option<String>,
    priority: Option<i64>,
    assignee: Option<String>,
    title: Option<String>,
    body: Option<String>,
    note: Option<String>,
}

async fn patch_ticket(
    State(st): State<AppState>,
    Path(key): Path<String>,
    Json(p): Json<TicketPatch>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    let ticket = ticket_or_404!(conn, key);

    if let Some(status) = &p.status {
        if !STATUSES.contains(&status.as_str()) {
            return Err(anyhow::anyhow!("invalid status '{}'", status).into());
        }
        db::set_status(&conn, ticket.id, status)?;
        db::add_event(
            &conn,
            "status",
            Some(ticket.id),
            None,
            &format!("{} → {}", ticket.ref_, status),
        )?;
        if status == "done" {
            // one decision closes the whole subtree: children are not separate reviews
            let closed = db::close_subtickets(&conn, ticket.id)?;
            if !closed.is_empty() {
                db::add_comment(
                    &conn,
                    ticket.id,
                    "bureau",
                    &format!(
                        "Accepted; {} sub-ticket(s) closed with it: {}",
                        closed.len(),
                        closed.join(", ")
                    ),
                )?;
            }
            db::rollup_parent(&conn, ticket.id)?;
        }
    }
    if let Some(priority) = p.priority {
        db::set_priority(&conn, ticket.id, priority)?;
    }
    if let Some(title) = &p.title {
        let body = p.body.clone().unwrap_or_else(|| ticket.body.clone());
        db::set_title_body(&conn, ticket.id, title, &body)?;
    } else if let Some(body) = &p.body {
        db::set_title_body(&conn, ticket.id, &ticket.title, body)?;
    }
    if let Some(assignee) = &p.assignee {
        assign_to(&conn, &ticket, assignee)?;
    }
    if let Some(note) = &p.note
        && !note.trim().is_empty()
    {
        db::add_comment(&conn, ticket.id, "human", note)?;
    }
    Ok(Json(
        json!({ "ticket": db::ticket_by_id(&conn, ticket.id)? }),
    ))
}

#[derive(Deserialize)]
struct CommentBody {
    body: String,
    #[serde(default)]
    author: Option<String>,
}

async fn add_comment(
    State(st): State<AppState>,
    Path(key): Path<String>,
    Json(c): Json<CommentBody>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    let ticket = ticket_or_404!(conn, key);
    if c.body.trim().is_empty() {
        return Err(anyhow::anyhow!("comment body is required").into());
    }
    let author = c.author.unwrap_or_else(|| "human".into());
    db::add_comment(&conn, ticket.id, &author, c.body.trim())?;
    db::add_event(
        &conn,
        "comment",
        Some(ticket.id),
        None,
        &format!("{author} commented on {}", ticket.ref_),
    )?;
    Ok(Json(json!({
        "ticket": db::ticket_by_id(&conn, ticket.id)?,
        "comments": db::comments(&conn, ticket.id)?,
    })))
}

/// One place for "who owns this ticket" rules.
///
/// Workers execute, managers only triage. Assigning a manager therefore means
/// "send it back to triage" (managers only see tickets with no assignee), and
/// clearing the assignee does the same for anything not started yet.
fn assign_to(conn: &rusqlite::Connection, ticket: &db::Ticket, slug: &str) -> anyhow::Result<()> {
    let slug = slug.trim();
    if slug.is_empty() {
        db::set_assignee(conn, ticket.id, None)?;
        if matches!(ticket.status.as_str(), "new" | "triaged" | "queued") {
            db::set_status(conn, ticket.id, "new")?;
        }
        db::add_event(
            conn,
            "assign",
            Some(ticket.id),
            None,
            &format!("{} unassigned → triage", ticket.ref_),
        )?;
        return Ok(());
    }
    let agent = db::agent_by_slug(conn, slug)?
        .ok_or_else(|| anyhow::anyhow!("agent {} not found", slug))?;
    if agent.role == "manager" {
        db::set_assignee(conn, ticket.id, None)?;
        if matches!(ticket.status.as_str(), "new" | "triaged" | "queued") {
            db::set_status(conn, ticket.id, "new")?;
        }
        db::add_event(
            conn,
            "assign",
            Some(ticket.id),
            Some(agent.id),
            &format!(
                "{} handed to manager {} for triage",
                ticket.ref_, agent.slug
            ),
        )?;
    } else {
        db::set_assignee(conn, ticket.id, Some(agent.id))?;
        if matches!(ticket.status.as_str(), "new" | "triaged") {
            db::set_status(conn, ticket.id, "queued")?;
        }
        db::add_event(
            conn,
            "assign",
            Some(ticket.id),
            Some(agent.id),
            &format!("{} assigned to {}", ticket.ref_, agent.slug),
        )?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct AssignBody {
    agent: String,
}

async fn assign_ticket(
    State(st): State<AppState>,
    Path(key): Path<String>,
    Json(a): Json<AssignBody>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    let ticket = ticket_or_404!(conn, key);
    assign_to(&conn, &ticket, &a.agent)?;
    Ok(Json(
        json!({ "ticket": db::ticket_by_id(&conn, ticket.id)? }),
    ))
}

#[derive(Deserialize)]
struct ClaimBody {
    agent: String,
}

async fn claim_ticket(
    State(st): State<AppState>,
    Path(key): Path<String>,
    Json(c): Json<ClaimBody>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    let ticket = ticket_or_404!(conn, key);
    let agent = db::agent_by_slug(&conn, &c.agent)?
        .ok_or_else(|| anyhow::anyhow!("agent {} not found", c.agent))?;
    if !db::claim(&conn, ticket.id, agent.id, 3600)? {
        return Err(anyhow::anyhow!(
            "{} is not claimable (status {})",
            ticket.ref_,
            ticket.status
        )
        .into());
    }
    db::add_event(
        &conn,
        "claim",
        Some(ticket.id),
        Some(agent.id),
        &format!("{} claimed {} (1h lease)", agent.slug, ticket.ref_),
    )?;
    Ok(Json(
        json!({ "ticket": db::ticket_by_id(&conn, ticket.id)? }),
    ))
}

// ---------------------------------------------------------------- events & dispatch

#[derive(Deserialize)]
struct EventQuery {
    limit: Option<i64>,
}

#[derive(Deserialize)]
struct LogQuery {
    #[serde(default)]
    lines: Option<usize>,
}

/// Tail of the agent's stdout/stderr for this ticket — the "chat window".
async fn ticket_log(
    State(st): State<AppState>,
    Path(key): Path<String>,
    Query(q): Query<LogQuery>,
) -> Result<Json<Value>, ApiError> {
    let (ref_, status, path) = {
        let conn = st.db.lock().unwrap();
        let t = ticket_or_404!(conn, key);
        let dir = conn
            .path()
            .map(|p| {
                std::path::Path::new(p)
                    .parent()
                    .unwrap_or(std::path::Path::new("."))
                    .to_path_buf()
            })
            .unwrap_or_default();
        let path = dir.join("logs").join(format!("{}.log", t.ref_));
        (t.ref_.clone(), t.status.clone(), path)
    };
    let bytes = std::fs::read(&path).unwrap_or_default();
    let start = bytes.len().saturating_sub(256 * 1024);
    let text = String::from_utf8_lossy(&bytes[start..]);
    let want = q.lines.unwrap_or(400).clamp(10, 4000);
    let mut lines: Vec<&str> = text.lines().collect();
    if lines.len() > want {
        lines = lines.split_off(lines.len() - want);
    }
    Ok(Json(json!({
        "ref": ref_,
        "status": status,
        "exists": path.exists(),
        "bytes": bytes.len(),
        "lines": lines,
    })))
}

async fn list_events(
    State(st): State<AppState>,
    Query(q): Query<EventQuery>,
) -> Result<Json<Value>, ApiError> {
    let conn = st.db.lock().unwrap();
    Ok(Json(
        json!({ "events": db::events(&conn, q.limit.unwrap_or(60))? }),
    ))
}

async fn dispatch_status(State(st): State<AppState>) -> Json<Value> {
    Json(json!({ "running": st.dispatching.load(Ordering::SeqCst) }))
}

async fn run_tick(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    if st.dispatching.swap(true, Ordering::SeqCst) {
        return Ok(Json(json!({ "status": "busy" })));
    }
    let state = st.clone();
    tokio::spawn(async move {
        let result = dispatch::tick(state.db.clone(), state.max_parallel, state.max_subtasks).await;
        {
            let conn = state.db.lock().unwrap();
            match result {
                Ok(rep) => {
                    let msg = format!(
                        "tick: {} manager job(s), {} worker job(s), {} recovered in {}ms",
                        rep.managers_started, rep.workers_started, rep.recovered, rep.ms
                    );
                    let _ = db::add_event(&conn, "tick", None, None, &msg);
                }
                Err(e) => {
                    let _ = db::add_event(&conn, "error", None, None, &format!("tick failed: {e}"));
                }
            }
        }
        state.dispatching.store(false, Ordering::SeqCst);
    });
    Ok(Json(json!({ "status": "started" })))
}
