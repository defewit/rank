use std::{
    collections::{HashMap, HashSet},
    env,
    fs::File,
    io::Read,
    net::SocketAddr,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, Context, Result};
use axum::{
    extract::{Form, Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Router,
};
use maud::{html, Markup, DOCTYPE};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use tower_http::{services::ServeDir, trace::TraceLayer};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[derive(Clone)]
struct AppState {
    db: Arc<Mutex<Connection>>,
    contests_dir: Arc<PathBuf>,
}

#[derive(Debug, Clone)]
struct Contest {
    slug: String,
    images: Vec<String>,
}

#[derive(Debug, Clone)]
struct Voter {
    id: i64,
    name: String,
}

#[derive(Debug, Clone)]
struct Pair {
    left: String,
    right: String,
}

#[derive(Debug, Clone)]
struct RankedImage {
    image: String,
    wins: u32,
    losses: u32,
    win_rate: f64,
}

#[derive(Debug, Clone)]
struct VoterSummary {
    name: String,
    rankings: Vec<RankedImage>,
}

#[derive(Deserialize)]
struct StartForm {
    name: String,
    reset: Option<String>,
}

#[derive(Deserialize)]
struct VoteForm {
    voter_id: i64,
    left: String,
    right: String,
    winner: String,
}

#[derive(Deserialize)]
struct VoterQuery {
    voter: Option<i64>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "rank=info,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let contests_dir =
        PathBuf::from(env::var("CONTESTS_DIR").unwrap_or_else(|_| "contests".to_string()));
    std::fs::create_dir_all(&contests_dir).context("creating contests directory")?;

    let db_path = env::var("DATABASE_URL").unwrap_or_else(|_| "rank.db".to_string());
    let conn = Connection::open(db_path).context("opening sqlite database")?;
    init_db(&conn).context("initializing database")?;

    let state = AppState {
        db: Arc::new(Mutex::new(conn)),
        contests_dir: Arc::new(contests_dir.clone()),
    };

    let app = Router::new()
        .route("/", get(index))
        .route("/:contest", get(contest_home))
        .route("/:contest/start", post(start_contest))
        .route("/:contest/vote", get(vote_page).post(submit_vote))
        .route("/:contest/results", get(results_page))
        .nest_service("/assets", ServeDir::new(contests_dir))
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let bind_addr: SocketAddr = env::var("BIND_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:3000".to_string())
        .parse()
        .context("parsing BIND_ADDR")?;
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    tracing::info!("listening on http://{bind_addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

fn init_db(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        PRAGMA foreign_keys = ON;

        CREATE TABLE IF NOT EXISTS voters (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            contest TEXT NOT NULL,
            name TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(contest, name)
        );

        CREATE TABLE IF NOT EXISTS votes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            contest TEXT NOT NULL,
            voter_id INTEGER NOT NULL REFERENCES voters(id) ON DELETE CASCADE,
            left_image TEXT NOT NULL,
            right_image TEXT NOT NULL,
            winner_image TEXT NOT NULL,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            UNIQUE(contest, voter_id, left_image, right_image)
        );
        "#,
    )?;
    Ok(())
}

async fn index(State(state): State<AppState>) -> Response {
    match list_contests(&state.contests_dir) {
        Ok(contests) => page("Image Rank", index_view(contests)).into_response(),
        Err(err) => error_page(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

async fn contest_home(
    State(state): State<AppState>,
    AxumPath(contest): AxumPath<String>,
) -> Response {
    match load_contest(&state.contests_dir, &contest) {
        Ok(contest) => page(&contest.slug, contest_home_view(&contest)).into_response(),
        Err(err) => not_found(err),
    }
}

async fn start_contest(
    State(state): State<AppState>,
    AxumPath(contest): AxumPath<String>,
    Form(form): Form<StartForm>,
) -> Response {
    if let Err(err) = load_contest(&state.contests_dir, &contest) {
        return not_found(err);
    }

    let name = form.name.trim();
    if name.is_empty() {
        let contest = match load_contest(&state.contests_dir, &contest) {
            Ok(contest) => contest,
            Err(err) => return not_found(err),
        };
        return page(
            &contest.slug,
            contest_home_view_with_error(&contest, "Enter your name to start."),
        )
        .into_response();
    }

    let reset_requested = form.reset.is_some();
    match start_or_resume_voter(&state, &contest, name, reset_requested) {
        Ok(StartOutcome::Resume(voter_id)) => {
            Redirect::to(&format!("/{contest}/vote?voter={voter_id}")).into_response()
        }
        Ok(StartOutcome::ConfirmReset {
            contest,
            voter,
            total,
        }) => page(
            &format!("Reset {} ratings", contest.slug),
            reset_confirmation_view(&contest, &voter, total),
        )
        .into_response(),
        Err(err) => error_page(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

async fn vote_page(
    State(state): State<AppState>,
    AxumPath(contest): AxumPath<String>,
    Query(query): Query<VoterQuery>,
) -> Response {
    let Some(voter_id) = query.voter else {
        return Redirect::to(&format!("/{contest}")).into_response();
    };

    match render_vote_or_results(&state, &contest, voter_id, false) {
        Ok(response) => response,
        Err(AppError::NotFound(err)) => not_found(err),
        Err(AppError::Other(err)) => error_page(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

async fn submit_vote(
    State(state): State<AppState>,
    AxumPath(contest): AxumPath<String>,
    headers: HeaderMap,
    Form(form): Form<VoteForm>,
) -> Response {
    let hx = headers.get("HX-Request").is_some();
    match save_vote(&state, &contest, &form) {
        Ok(()) => match render_vote_or_results(&state, &contest, form.voter_id, hx) {
            Ok(response) => response,
            Err(AppError::NotFound(err)) => not_found(err),
            Err(AppError::Other(err)) => error_page(StatusCode::INTERNAL_SERVER_ERROR, err),
        },
        Err(AppError::NotFound(err)) => not_found(err),
        Err(AppError::Other(err)) => error_page(StatusCode::BAD_REQUEST, err),
    }
}

async fn results_page(
    State(state): State<AppState>,
    AxumPath(contest): AxumPath<String>,
) -> Response {
    match load_results(&state, &contest) {
        Ok((contest, combined, voters)) => page(
            &format!("{} results", contest.slug),
            results_view(&contest, &combined, &voters),
        )
        .into_response(),
        Err(AppError::NotFound(err)) => not_found(err),
        Err(AppError::Other(err)) => error_page(StatusCode::INTERNAL_SERVER_ERROR, err),
    }
}

fn render_vote_or_results(
    state: &AppState,
    contest: &str,
    voter_id: i64,
    fragment: bool,
) -> std::result::Result<Response, AppError> {
    let contest_data = load_contest(&state.contests_dir, contest).map_err(AppError::NotFound)?;
    let voter = get_voter(state, contest, voter_id)?;
    let pairs = all_pairs(&contest_data.images);
    let progress = completed_count(state, contest, voter_id, &pairs)?;

    if let Some(pair) = next_pair(state, contest, voter_id, &pairs)? {
        let body = vote_view(&contest_data, &voter, &pair, progress, pairs.len());
        if fragment {
            Ok(Html(body.into_string()).into_response())
        } else {
            Ok(page(&format!("Vote - {}", contest_data.slug), body).into_response())
        }
    } else {
        let (contest_data, combined, voters) = load_results(state, contest)?;
        let body = html! {
            div id="main" {
                (finished_view(&contest_data, &voter))
                (results_content(&contest_data, &combined, &voters))
            }
        };
        if fragment {
            Ok(Html(body.into_string()).into_response())
        } else {
            Ok(page(&format!("{} results", contest_data.slug), body).into_response())
        }
    }
}

fn load_contest(contests_dir: &Path, slug: &str) -> Result<Contest> {
    validate_slug(slug)?;
    let dir = contests_dir.join(slug);
    if !dir.is_dir() {
        return Err(anyhow!("contest not found: {slug}"));
    }

    let mut images = Vec::new();
    for entry in
        std::fs::read_dir(&dir).with_context(|| format!("reading contest directory {slug}"))?
    {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && is_image(&path) {
            if let Some(file_name) = path.file_name().and_then(|name| name.to_str()) {
                images.push(file_name.to_string());
            }
        }
    }
    images.sort_by_key(|name| name.to_lowercase());

    if images.len() < 2 {
        return Err(anyhow!("contest {slug} needs at least two image files"));
    }

    Ok(Contest {
        slug: slug.to_string(),
        images,
    })
}

fn list_contests(contests_dir: &Path) -> Result<Vec<Contest>> {
    let mut contests = Vec::new();
    for entry in std::fs::read_dir(contests_dir).context("reading contests directory")? {
        let entry = entry?;
        if !entry.path().is_dir() {
            continue;
        }
        let Some(slug) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if validate_slug(&slug).is_ok() {
            if let Ok(contest) = load_contest(contests_dir, &slug) {
                contests.push(contest);
            }
        }
    }
    contests.sort_by(|a, b| a.slug.cmp(&b.slug));
    Ok(contests)
}

fn validate_slug(slug: &str) -> Result<()> {
    let path = Path::new(slug);
    if slug.is_empty()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        || !slug
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(anyhow!("invalid contest path"));
    }
    Ok(())
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "gif" | "webp" | "avif" | "svg"
            )
        })
        .unwrap_or(false)
}

enum StartOutcome {
    Resume(i64),
    ConfirmReset {
        contest: Contest,
        voter: Voter,
        total: usize,
    },
}

fn start_or_resume_voter(
    state: &AppState,
    contest: &str,
    name: &str,
    reset_requested: bool,
) -> Result<StartOutcome> {
    let contest_data = load_contest(&state.contests_dir, contest)?;
    let voter_id = find_or_create_voter(state, contest, name)?;
    let pairs = all_pairs(&contest_data.images);
    let completed = completed_count(state, contest, voter_id, &pairs)?;

    if completed == pairs.len() && !reset_requested {
        return Ok(StartOutcome::ConfirmReset {
            contest: contest_data,
            voter: Voter {
                id: voter_id,
                name: name.to_string(),
            },
            total: pairs.len(),
        });
    }

    if reset_requested {
        reset_voter_votes(state, contest, voter_id)?;
    }

    Ok(StartOutcome::Resume(voter_id))
}

fn find_or_create_voter(state: &AppState, contest: &str, name: &str) -> Result<i64> {
    let conn = state.db.lock().expect("database mutex poisoned");
    conn.execute(
        "INSERT INTO voters (contest, name) VALUES (?1, ?2) ON CONFLICT(contest, name) DO NOTHING",
        params![contest, name],
    )?;
    let voter_id: i64 = conn.query_row(
        "SELECT id FROM voters WHERE contest = ?1 AND name = ?2",
        params![contest, name],
        |row| row.get(0),
    )?;
    Ok(voter_id)
}

fn reset_voter_votes(state: &AppState, contest: &str, voter_id: i64) -> Result<()> {
    let conn = state.db.lock().expect("database mutex poisoned");
    conn.execute(
        "DELETE FROM votes WHERE contest = ?1 AND voter_id = ?2",
        params![contest, voter_id],
    )?;
    Ok(())
}

fn get_voter(
    state: &AppState,
    contest: &str,
    voter_id: i64,
) -> std::result::Result<Voter, AppError> {
    let conn = state.db.lock().expect("database mutex poisoned");
    conn.query_row(
        "SELECT id, name FROM voters WHERE contest = ?1 AND id = ?2",
        params![contest, voter_id],
        |row| {
            Ok(Voter {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound(anyhow!("voter not found")))
}

fn all_pairs(images: &[String]) -> Vec<Pair> {
    let mut pairs = Vec::new();
    for left_idx in 0..images.len() {
        for right_idx in (left_idx + 1)..images.len() {
            pairs.push(Pair {
                left: images[left_idx].clone(),
                right: images[right_idx].clone(),
            });
        }
    }
    pairs
}

fn completed_count(
    state: &AppState,
    contest: &str,
    voter_id: i64,
    pairs: &[Pair],
) -> Result<usize> {
    let completed = completed_pairs(state, contest, voter_id)?;
    Ok(pairs
        .iter()
        .filter(|pair| completed.contains(&(pair.left.clone(), pair.right.clone())))
        .count())
}

fn next_pair(
    state: &AppState,
    contest: &str,
    voter_id: i64,
    pairs: &[Pair],
) -> std::result::Result<Option<Pair>, AppError> {
    let completed = completed_pairs(state, contest, voter_id)?;
    let remaining = pairs
        .iter()
        .filter(|pair| !completed.contains(&(pair.left.clone(), pair.right.clone())))
        .collect::<Vec<_>>();

    Ok(random_index(remaining.len()).map(|idx| remaining[idx].clone()))
}

fn completed_pairs(
    state: &AppState,
    contest: &str,
    voter_id: i64,
) -> Result<HashSet<(String, String)>> {
    let conn = state.db.lock().expect("database mutex poisoned");
    let mut stmt = conn.prepare(
        "SELECT left_image, right_image FROM votes WHERE contest = ?1 AND voter_id = ?2",
    )?;
    let rows = stmt.query_map(params![contest, voter_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut completed = HashSet::new();
    for row in rows {
        completed.insert(row?);
    }
    Ok(completed)
}

fn save_vote(
    state: &AppState,
    contest: &str,
    form: &VoteForm,
) -> std::result::Result<(), AppError> {
    let contest_data = load_contest(&state.contests_dir, contest).map_err(AppError::NotFound)?;
    get_voter(state, contest, form.voter_id)?;
    let pairs = all_pairs(&contest_data.images);
    let valid_pair = pairs
        .iter()
        .any(|pair| pair.left == form.left && pair.right == form.right);
    let valid_winner = form.winner == form.left || form.winner == form.right;
    if !valid_pair || !valid_winner {
        return Err(AppError::Other(anyhow!("invalid vote")));
    }

    let conn = state.db.lock().expect("database mutex poisoned");
    conn.execute(
        r#"
        INSERT INTO votes (contest, voter_id, left_image, right_image, winner_image)
        VALUES (?1, ?2, ?3, ?4, ?5)
        ON CONFLICT(contest, voter_id, left_image, right_image)
        DO UPDATE SET winner_image = excluded.winner_image, created_at = CURRENT_TIMESTAMP
        "#,
        params![contest, form.voter_id, form.left, form.right, form.winner],
    )?;
    Ok(())
}

fn load_results(
    state: &AppState,
    contest: &str,
) -> std::result::Result<(Contest, Vec<RankedImage>, Vec<VoterSummary>), AppError> {
    let contest_data = load_contest(&state.contests_dir, contest).map_err(AppError::NotFound)?;
    let conn = state.db.lock().expect("database mutex poisoned");
    let combined = rankings_for_query(&conn, &contest_data, None)?;

    let mut stmt =
        conn.prepare("SELECT id, name FROM voters WHERE contest = ?1 ORDER BY lower(name)")?;
    let voters = stmt
        .query_map(params![contest], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .map(|row| {
            let (id, name) = row?;
            let rankings = rankings_for_query(&conn, &contest_data, Some(id))?;
            Ok(VoterSummary { name, rankings })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok((contest_data, combined, voters))
}

fn rankings_for_query(
    conn: &Connection,
    contest: &Contest,
    voter_id: Option<i64>,
) -> Result<Vec<RankedImage>> {
    let mut scores: HashMap<String, (u32, u32)> = contest
        .images
        .iter()
        .map(|image| (image.clone(), (0, 0)))
        .collect();

    let sql = if voter_id.is_some() {
        "SELECT left_image, right_image, winner_image FROM votes WHERE contest = ?1 AND voter_id = ?2"
    } else {
        "SELECT left_image, right_image, winner_image FROM votes WHERE contest = ?1"
    };
    let mut stmt = conn.prepare(sql)?;
    let mut rows = if let Some(voter_id) = voter_id {
        stmt.query(params![contest.slug, voter_id])?
    } else {
        stmt.query(params![contest.slug])?
    };

    while let Some(row) = rows.next()? {
        let left: String = row.get(0)?;
        let right: String = row.get(1)?;
        let winner: String = row.get(2)?;
        let loser = if winner == left { right } else { left };
        if let Some((wins, _)) = scores.get_mut(&winner) {
            *wins += 1;
        }
        if let Some((_, losses)) = scores.get_mut(&loser) {
            *losses += 1;
        }
    }

    let mut rankings = scores
        .into_iter()
        .map(|(image, (wins, losses))| {
            let total = wins + losses;
            RankedImage {
                image,
                wins,
                losses,
                win_rate: if total == 0 {
                    0.0
                } else {
                    wins as f64 / total as f64
                },
            }
        })
        .collect::<Vec<_>>();

    rankings.sort_by(|a, b| {
        b.wins
            .cmp(&a.wins)
            .then_with(|| a.losses.cmp(&b.losses))
            .then_with(|| a.image.cmp(&b.image))
    });
    Ok(rankings)
}

fn page(title: &str, content: Markup) -> Html<String> {
    Html(
        html! {
            (DOCTYPE)
            html lang="en" data-theme="light" {
                head {
                    meta charset="utf-8";
                    meta name="viewport" content="width=device-width, initial-scale=1";
                    title { (title) }
                    script src="https://cdn.tailwindcss.com" {}
                    link href="https://cdn.jsdelivr.net/npm/daisyui@4.12.10/dist/full.min.css" rel="stylesheet" type="text/css";
                    script src="https://unpkg.com/htmx.org@1.9.12" {}
                }
                body class="min-h-screen bg-base-200 text-base-content" {
                    main class="mx-auto max-w-6xl px-4 py-8" {
                        (content)
                    }
                }
            }
        }
        .into_string(),
    )
}

fn index_view(contests: Vec<Contest>) -> Markup {
    html! {
        div class="space-y-6" {
            div {
                h1 class="text-3xl font-bold" { "Image Rank" }
                p class="mt-2 text-base-content/70" { "Choose a contest to start ranking." }
            }
            div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-3" {
                @for contest in &contests {
                    a class="card bg-base-100 shadow-sm transition hover:shadow-md" href=(format!("/{}", contest.slug)) {
                        div class="card-body" {
                            h2 class="card-title" { (contest.slug) }
                            p { (contest.images.len()) " images" }
                        }
                    }
                }
                @if contests.is_empty() {
                    div class="alert" { "No contests found. Add image directories under the contests directory." }
                }
            }
        }
    }
}

fn contest_home_view(contest: &Contest) -> Markup {
    contest_home_view_inner(contest, None)
}

fn contest_home_view_with_error(contest: &Contest, message: &str) -> Markup {
    contest_home_view_inner(contest, Some(message))
}

fn contest_home_view_inner(contest: &Contest, error: Option<&str>) -> Markup {
    let total_pairs = contest.images.len() * (contest.images.len() - 1) / 2;
    html! {
        div class="space-y-6" {
            div class="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between" {
                div {
                    a class="link link-hover text-sm" href="/" { "All contests" }
                    h1 class="mt-2 text-3xl font-bold" { (contest.slug) }
                    p class="mt-2 text-base-content/70" {
                        (contest.images.len()) " images, " (total_pairs) " pairwise votes per person. Use the same name to resume unfinished ratings."
                    }
                }
                a class="btn btn-outline" href=(format!("/{}/results", contest.slug)) { "View results" }
            }

            @if let Some(error) = error {
                div class="alert alert-error" { (error) }
            }

            form class="card bg-base-100 shadow-sm" method="post" action=(format!("/{}/start", contest.slug)) {
                div class="card-body gap-4" {
                    label class="form-control w-full max-w-md" {
                        div class="label" { span class="label-text" { "Your name" } }
                        input class="input input-bordered" type="text" name="name" autocomplete="name" required;
                    }
                    div class="card-actions" {
                        button class="btn btn-primary" type="submit" { "Start, resume, or redo ratings" }
                    }
                }
            }

            div class="grid grid-cols-2 gap-3 sm:grid-cols-4 lg:grid-cols-6" {
                @for image in contest.images.iter().take(12) {
                    img class="aspect-square rounded bg-base-300 object-cover" src=(asset_path(contest, image)) alt=(image);
                }
            }
        }
    }
}

fn reset_confirmation_view(contest: &Contest, voter: &Voter, total: usize) -> Markup {
    html! {
        div class="min-h-[60vh]" {
            dialog class="modal modal-open" open {
                div class="modal-box" {
                    h1 class="text-xl font-bold" { "Reset ratings?" }
                    p class="mt-3 text-base-content/70" {
                        (voter.name) " has already cast all " (total) " votes for " (contest.slug) ". Resetting will delete those votes and start over."
                    }
                    div class="modal-action" {
                        a class="btn" href=(format!("/{}/results", contest.slug)) { "Cancel" }
                        form method="post" action=(format!("/{}/start", contest.slug)) onsubmit="return confirm('Reset all votes for this name?')" {
                            input type="hidden" name="name" value=(voter.name);
                            input type="hidden" name="reset" value="1";
                            button class="btn btn-error" type="submit" { "Reset votes" }
                        }
                    }
                }
            }
        }
    }
}

fn vote_view(
    contest: &Contest,
    voter: &Voter,
    pair: &Pair,
    completed: usize,
    total: usize,
) -> Markup {
    let next_number = completed + 1;
    let images = display_order(pair);
    html! {
        div id="main" class="space-y-6" {
            div class="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between" {
                div {
                    a class="link link-hover text-sm" href=(format!("/{}", contest.slug)) { (contest.slug) }
                    h1 class="mt-2 text-2xl font-bold" { "Pick the image you like better" }
                    p class="mt-1 text-base-content/70" { (voter.name) " - pair " (next_number) " of " (total) }
                }
                a class="btn btn-outline" href=(format!("/{}/results", contest.slug)) { "Results" }
            }
            progress class="progress progress-primary w-full" value=(completed) max=(total) {}
            div class="grid gap-4 md:grid-cols-2" {
                @for image in images {
                    (vote_card(contest, voter, pair, image))
                }
            }
        }
    }
}

fn display_order(pair: &Pair) -> [&str; 2] {
    if random_bool() {
        [&pair.left, &pair.right]
    } else {
        [&pair.right, &pair.left]
    }
}

fn random_bool() -> bool {
    random_u64() % 2 == 0
}

fn random_index(len: usize) -> Option<usize> {
    if len == 0 {
        None
    } else {
        Some((random_u64() as usize) % len)
    }
}

fn random_u64() -> u64 {
    let mut bytes = [0u8; 8];
    if File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok()
    {
        return u64::from_ne_bytes(bytes);
    }

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0)
}

fn vote_card(contest: &Contest, voter: &Voter, pair: &Pair, image: &str) -> Markup {
    html! {
        form method="post" action=(format!("/{}/vote", contest.slug)) hx-post=(format!("/{}/vote", contest.slug)) hx-target="#main" hx-swap="outerHTML" {
            input type="hidden" name="voter_id" value=(voter.id);
            input type="hidden" name="left" value=(pair.left);
            input type="hidden" name="right" value=(pair.right);
            input type="hidden" name="winner" value=(image);
            button class="group w-full overflow-hidden rounded bg-base-100 p-0 text-left shadow-sm transition hover:shadow-md focus:outline-none focus:ring-2 focus:ring-primary" type="submit" {
                img class="h-[55vh] max-h-[620px] min-h-72 w-full bg-base-300 object-contain p-2" src=(asset_path(contest, image)) alt=(image);
                div class="flex justify-center p-4" {
                    span class="btn btn-primary btn-sm pointer-events-none" { "Choose this image" }
                }
            }
        }
    }
}

fn finished_view(contest: &Contest, voter: &Voter) -> Markup {
    html! {
        div class="alert alert-success" {
            div {
                div class="font-semibold" { "Ratings complete for " (voter.name) "." }
                div class="text-sm" { "Results stay available; restarting requires confirmation." }
            }
            form method="post" action=(format!("/{}/start", contest.slug)) {
                input type="hidden" name="name" value=(voter.name);
                button class="btn btn-sm" type="submit" { "Redo" }
            }
        }
    }
}

fn results_view(contest: &Contest, combined: &[RankedImage], voters: &[VoterSummary]) -> Markup {
    html! {
        div id="main" class="space-y-6" {
            (results_content(contest, combined, voters))
        }
    }
}

fn results_content(contest: &Contest, combined: &[RankedImage], voters: &[VoterSummary]) -> Markup {
    html! {
        div class="space-y-6" {
            div class="flex flex-col gap-3 sm:flex-row sm:items-end sm:justify-between" {
                div {
                    a class="link link-hover text-sm" href=(format!("/{}", contest.slug)) { (contest.slug) }
                    h1 class="mt-2 text-3xl font-bold" { "Results" }
                    p class="mt-2 text-base-content/70" { "Ranked by pairwise wins." }
                }
                a class="btn btn-primary" href=(format!("/{}", contest.slug)) { "Add or redo ratings" }
            }
            section class="space-y-3" {
                h2 class="text-xl font-semibold" { "Combined rankings" }
                (ranking_table(contest, combined))
            }
            section class="space-y-3" {
                h2 class="text-xl font-semibold" { "Individual rankings" }
                @if voters.is_empty() {
                    div class="alert" { "No votes yet." }
                } @else {
                    div class="grid gap-4 lg:grid-cols-2" {
                        @for voter in voters {
                            div class="card bg-base-100 shadow-sm" {
                                div class="card-body" {
                                    h3 class="card-title" { (voter.name) }
                                    (ranking_table(contest, &voter.rankings))
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn ranking_table(contest: &Contest, rankings: &[RankedImage]) -> Markup {
    html! {
        div class="overflow-x-auto rounded bg-base-100" {
            table class="table" {
                thead {
                    tr {
                        th { "#" }
                        th { "Image" }
                        th { "Wins" }
                        th { "Losses" }
                        th { "Win rate" }
                    }
                }
                tbody {
                    @for (idx, ranking) in rankings.iter().enumerate() {
                        tr {
                            th { (idx + 1) }
                            td {
                                div class="flex items-center gap-3" {
                                    img class="h-14 w-14 rounded bg-base-300 object-cover" src=(asset_path(contest, &ranking.image)) alt=(ranking.image);
                                    span class="max-w-52 truncate" { (ranking.image) }
                                }
                            }
                            td { (ranking.wins) }
                            td { (ranking.losses) }
                            td { (format!("{:.0}%", ranking.win_rate * 100.0)) }
                        }
                    }
                }
            }
        }
    }
}

fn asset_path(contest: &Contest, image: &str) -> String {
    format!("/assets/{}/{}", contest.slug, urlencoding::encode(image))
}

fn not_found(err: anyhow::Error) -> Response {
    error_page(StatusCode::NOT_FOUND, err)
}

fn error_page(status: StatusCode, err: anyhow::Error) -> Response {
    (
        status,
        page(
            status.canonical_reason().unwrap_or("Error"),
            html! {
                div class="alert alert-error" {
                    div {
                        div class="font-semibold" { (status) }
                        div { (err.to_string()) }
                    }
                }
            },
        ),
    )
        .into_response()
}

#[derive(Debug)]
enum AppError {
    NotFound(anyhow::Error),
    Other(anyhow::Error),
}

impl From<anyhow::Error> for AppError {
    fn from(value: anyhow::Error) -> Self {
        Self::Other(value)
    }
}

impl From<rusqlite::Error> for AppError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Other(value.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_state(images: &[&str]) -> (AppState, PathBuf) {
        let root =
            env::temp_dir().join(format!("rank-test-{}-{}", std::process::id(), random_u64()));
        let contest_dir = root.join("contest");
        std::fs::create_dir_all(&contest_dir).expect("create contest directory");
        for image in images {
            File::create(contest_dir.join(image)).expect("create image placeholder");
        }

        let conn = Connection::open_in_memory().expect("open test database");
        init_db(&conn).expect("initialize test database");
        (
            AppState {
                db: Arc::new(Mutex::new(conn)),
                contests_dir: Arc::new(root.clone()),
            },
            root,
        )
    }

    fn vote_count(state: &AppState, contest: &str, voter_id: i64) -> i64 {
        let conn = state.db.lock().expect("database mutex poisoned");
        conn.query_row(
            "SELECT COUNT(*) FROM votes WHERE contest = ?1 AND voter_id = ?2",
            params![contest, voter_id],
            |row| row.get(0),
        )
        .expect("count votes")
    }

    #[test]
    fn start_resumes_existing_incomplete_voter_without_deleting_votes() {
        let (state, root) = test_state(&["a.svg", "b.svg", "c.svg"]);
        let voter_id =
            match start_or_resume_voter(&state, "contest", "Ada", false).expect("start voter") {
                StartOutcome::Resume(voter_id) => voter_id,
                StartOutcome::ConfirmReset { .. } => panic!("new voter should not need reset"),
            };

        save_vote(
            &state,
            "contest",
            &VoteForm {
                voter_id,
                left: "a.svg".to_string(),
                right: "b.svg".to_string(),
                winner: "a.svg".to_string(),
            },
        )
        .expect("save vote");

        let resumed_id =
            match start_or_resume_voter(&state, "contest", "Ada", false).expect("resume voter") {
                StartOutcome::Resume(voter_id) => voter_id,
                StartOutcome::ConfirmReset { .. } => panic!("incomplete voter should resume"),
            };

        assert_eq!(resumed_id, voter_id);
        assert_eq!(vote_count(&state, "contest", voter_id), 1);
        std::fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn complete_voter_must_confirm_before_resetting_votes() {
        let (state, root) = test_state(&["a.svg", "b.svg"]);
        let voter_id =
            match start_or_resume_voter(&state, "contest", "Ada", false).expect("start voter") {
                StartOutcome::Resume(voter_id) => voter_id,
                StartOutcome::ConfirmReset { .. } => panic!("new voter should not need reset"),
            };
        save_vote(
            &state,
            "contest",
            &VoteForm {
                voter_id,
                left: "a.svg".to_string(),
                right: "b.svg".to_string(),
                winner: "b.svg".to_string(),
            },
        )
        .expect("save vote");

        assert!(matches!(
            start_or_resume_voter(&state, "contest", "Ada", false).expect("request reset"),
            StartOutcome::ConfirmReset { .. }
        ));
        assert_eq!(vote_count(&state, "contest", voter_id), 1);

        assert!(matches!(
            start_or_resume_voter(&state, "contest", "Ada", true).expect("confirm reset"),
            StartOutcome::Resume(id) if id == voter_id
        ));
        assert_eq!(vote_count(&state, "contest", voter_id), 0);
        std::fs::remove_dir_all(root).expect("remove test directory");
    }
}
