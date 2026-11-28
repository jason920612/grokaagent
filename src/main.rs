use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand};
use grokaagent::auth;
use grokaagent::config::ProviderConfig;
use grokaagent::events::JsonlSink;
use grokaagent::kit::{self, KernelSpec};
use grokaagent::provider::{AnyProvider, ReasoningEffort};
use grokaagent::task::TaskHub;
use grokaagent::tui::{self, TuiOptions};
use grokaagent::worker::{self, WorkerConfig, WorkerMode};

#[derive(Parser)]
#[command(name = "grokaagent", version, about = "Event-loop agent with xAI Grok OAuth or an OpenAI-compatible API")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Args, Clone, Debug, Default)]
struct ApiArgs {
    /// OpenAI-compatible base URL, e.g. http://host:port/v1
    #[arg(long)]
    base_url: Option<String>,
    /// Bearer token for a custom endpoint (optional for some local servers).
    #[arg(long)]
    api_key: Option<String>,
    /// Context window, e.g. 262K or 262144
    #[arg(long)]
    context: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Copy this binary to ~/.cargo/bin so `grokaagent` works from any directory.
    Install,
    /// Download the latest GitHub Release and replace this binary.
    Update,
    /// Sign in to xAI with the device-code OAuth flow.
    Login,
    /// Delete the saved xAI OAuth tokens.
    Logout,
    /// List folders granted to projects beyond their workspace, or revoke one.
    Grants {
        /// Remove this folder from every project's grants.
        #[arg(long)]
        revoke: Option<PathBuf>,
    },
    /// Run one agent turn-loop (headless).
    Run {
        prompt: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "groka-events.jsonl")]
        events: PathBuf,
        #[arg(long, default_value_t = 0, help = "0 = unlimited (default)")]
        max_turns: u32,
        #[arg(long)]
        web_search: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long, default_value = "high", value_parser = parse_reasoning)]
        reasoning: ReasoningEffort,
        /// Follow-up user message, sent each time the agent waits for input
        /// (repeatable; in order). For scripted multi-turn runs.
        #[arg(long = "then")]
        then: Vec<String>,
        /// Run in task mode with this goal: the user's proxy (a separate
        /// model call) pushes the agent until it is satisfied or hands the
        /// task back. The prompt becomes optional.
        #[arg(long)]
        task: Option<String>,
        /// Acceptance criteria and preferences for --task.
        #[arg(long, requires = "task")]
        criteria: Option<String>,
        #[command(flatten)]
        api: ApiArgs,
    },
    /// Interactive terminal UI.
    Tui {
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "groka-events.jsonl")]
        events: PathBuf,
        #[arg(long, default_value_t = 0, help = "0 = unlimited (default)")]
        max_turns: u32,
        /// Disable search (on by default): Grok's web_search / x_search, or
        /// `grok_search` through the Grok login for other models.
        #[arg(long = "no-web-search", default_value_t = false)]
        no_web_search: bool,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long, default_value = "high", value_parser = parse_reasoning)]
        reasoning: ReasoningEffort,
        /// Start with ultracode on: workflows for every substantive task.
        #[arg(long)]
        ultracode: bool,
        #[command(flatten)]
        api: ApiArgs,
    },
    /// A2A worker (spawned by a parent; handshake JSON on the first stdout line).
    Worker {
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 1)]
        depth: u32,
        #[arg(long)]
        parent_run: Option<String>,
        /// Stable run id for the worker's session (the parent picks it so it can
        /// tell the child's own events from its descendants').
        #[arg(long, default_value = "")]
        run_id: String,
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: String,
        #[arg(long, default_value = "groka-events.jsonl")]
        events: PathBuf,
        #[arg(long, default_value = "grok")]
        mode: String,
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        /// Turn budget per message; hitting it pauses the child (0 = unlimited).
        #[arg(long, default_value_t = 0)]
        max_turns: u32,
        #[arg(long, default_value = "high", value_parser = parse_reasoning)]
        reasoning: ReasoningEffort,
        /// Give this child search: Grok's server tools, or `grok_search` on
        /// other backends when a Grok login exists.
        #[arg(long)]
        search: bool,
        /// JSON file with a result schema: the child hands in its answer
        /// through `submit_result` (a workflow agent's structured output).
        #[arg(long)]
        result_schema: Option<PathBuf>,
        /// Stdin is a pipe the parent holds: exit when it closes, so a child
        /// never outlives a parent that was killed.
        #[arg(long)]
        lifeline: bool,
        #[command(flatten)]
        api: ApiArgs,
    },
}

fn parse_reasoning(s: &str) -> Result<ReasoningEffort, String> {
    ReasoningEffort::parse(s).ok_or_else(|| {
        format!("unknown --reasoning `{s}` (low|medium|high|xhigh)")
    })
}

#[tokio::main]
async fn main() {
    if let Err(e) = real_main().await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn wants_auto_update(cmd: &Option<Command>) -> bool {
    matches!(cmd, None | Some(Command::Tui { .. }))
}

fn boot_provider(
    api: ApiArgs,
    model: Option<String>,
    persist: bool,
) -> grokaagent::Result<(ProviderConfig, String)> {
    let override_set = api.base_url.is_some()
        || api.api_key.is_some()
        || api.context.is_some()
        || model.is_some();
    if persist && override_set {
        // Persist only explicit CLI overrides on top of the saved file, never
        // ambient env vars like OPENAI_API_KEY.
        let mut saved = ProviderConfig::load_saved();
        saved.apply_cli(
            api.base_url.clone(),
            api.api_key.clone(),
            api.context.as_deref(),
            model.as_deref(),
        );
        let _ = saved.save();
    }
    let mut cfg = ProviderConfig::load();
    cfg.apply_cli(
        api.base_url,
        api.api_key,
        api.context.as_deref(),
        model.as_deref(),
    );
    let model = cfg.effective_model().to_string();
    if cfg.route().is_openai() && model.is_empty() {
        return Err(grokaagent::Error::Provider(
            "custom API needs --model (or GROKA_MODEL / saved provider.json)".into(),
        ));
    }
    Ok((cfg, model))
}

async fn real_main() -> grokaagent::Result<()> {
    grokaagent::install::cleanup_old_exe();
    let cli = Cli::parse();
    if wants_auto_update(&cli.command) {
        match grokaagent::update::auto_update().await {
            grokaagent::update::Outcome::Updated { from, to } => {
                eprintln!("updated grokaagent {from} -> {to}; relaunching");
                grokaagent::update::reexec()?;
            }
            grokaagent::update::Outcome::UpToDate { .. }
            | grokaagent::update::Outcome::Skipped { .. } => {}
        }
    }
    let auth_path = auth::default_auth_path()?;
    match cli.command {
        None => {
            let (_, model) = boot_provider(ApiArgs::default(), None, false)?;
            tui::run_tui(TuiOptions {
                model,
                events: PathBuf::from("groka-events.jsonl"),
                workspace: std::env::current_dir()?,
                max_turns: 0,
                web_search: true,
                dispatcher: false,
                child_model: String::new(),
                reasoning_effort: ReasoningEffort::High,
                ultracode: false,
                workflow_size: Default::default(),
            })
            .await?;
        }
        Some(Command::Install) => {
            let dest = grokaagent::install::install_current_exe()?;
            let bin_dir = dest.parent().unwrap_or(dest.as_path());
            println!("installed {}", dest.display());
            if grokaagent::install::path_contains(bin_dir) {
                println!("open a new terminal if this shell still cannot find grokaagent");
            } else {
                println!(
                    "add this directory to PATH, then open a new terminal:\n  {}",
                    bin_dir.display()
                );
            }
        }
        Some(Command::Update) => {
            match grokaagent::update::update_now().await? {
                grokaagent::update::Outcome::Updated { from, to } => {
                    println!("updated {from} -> {to}");
                }
                grokaagent::update::Outcome::UpToDate { version } => {
                    println!("already up to date ({version})");
                }
                grokaagent::update::Outcome::Skipped { reason } => {
                    println!("update skipped: {reason}");
                }
            }
        }
        Some(Command::Login) => {
            auth::login(&auth_path).await?;
        }
        Some(Command::Logout) => {
            auth::delete_auth_file(&auth_path)?;
            println!("logged out");
        }
        Some(Command::Grants { revoke }) => {
            let Some(store) = grokaagent::grants::Store::default_store() else {
                return Ok(());
            };
            if let Some(path) = revoke {
                let n = store.revoke(None, &path)?;
                println!("revoked {n} grant(s) for {}", path.display());
            } else {
                let all = store.list_all();
                if all.is_empty() {
                    println!("no permanent grants (session grants end with their conversation)");
                }
                for (ws, list) in all {
                    println!("{ws}");
                    for g in list {
                        println!("  + {}  ({})", g.path.display(), g.reason);
                    }
                }
            }
        }
        Some(Command::Tui {
            model,
            events,
            max_turns,
            no_web_search,
            workspace,
            reasoning,
            ultracode,
            api,
        }) => {
            let (_, model) = boot_provider(api, model, true)?;
            tui::run_tui(TuiOptions {
                model,
                events,
                workspace: match workspace {
                    Some(p) => p,
                    None => std::env::current_dir()?,
                },
                max_turns,
                web_search: !no_web_search,
                dispatcher: false,
                child_model: String::new(),
                reasoning_effort: reasoning,
                ultracode,
                workflow_size: Default::default(),
            })
            .await?;
        }
        Some(Command::Run {
            prompt,
            model,
            events,
            max_turns,
            web_search,
            workspace,
            reasoning,
            then,
            task,
            criteria,
            api,
        }) => {
            let task = task.map(|t| t.trim().to_string());
            if task.as_deref() == Some("") {
                return Err(grokaagent::Error::EmptyPrompt);
            }
            let prompt = match (prompt, &task) {
                (Some(p), _) => p,
                // Task mode needs no prompt of its own: the proxy opens.
                (None, Some(_)) => grokaagent::task::KICK.to_string(),
                (None, None) => {
                    let mut buf = String::new();
                    io::stdin().read_to_string(&mut buf)?;
                    buf
                }
            };
            let prompt = prompt.trim().to_string();
            if prompt.is_empty() {
                return Err(grokaagent::Error::EmptyPrompt);
            }
            let workspace = match workspace {
                Some(p) => p,
                None => std::env::current_dir()?,
            };
            let (cfg, model) = boot_provider(api, model, false)?;
            let mut sink: Arc<dyn grokaagent::events::EventSink> = Arc::new(JsonlSink::create(&events)?);
            let mut inbox = None;
            // In memory only (no session id): nothing is persisted.
            let hub = task.as_ref().map(|goal| {
                let hub = TaskHub::new("");
                hub.start_task(goal.as_str(), criteria.unwrap_or_default());
                hub
            });
            if let Some(hub) = &hub {
                // The session stays open while the proxy keeps pushing.
                let (driver, rx) = kit::TaskDriver::new(sink, hub.clone(), then);
                sink = driver;
                inbox = Some(rx);
            } else if !then.is_empty() {
                let (feeder, rx) = kit::Followups::new(sink, then);
                sink = feeder;
                inbox = Some(rx);
            }
            let provider = AnyProvider::connect(&cfg, Some(model.clone()))?;
            let server_tools = kit::search_tools(
                web_search,
                cfg.route_for(&model).is_openai(),
                grokaagent::grok_search::grok_login_available(),
            );
            let context_window = cfg.window_tokens_for(&model);
            let outcome = kit::run_with_nursery(
                &provider,
                sink,
                KernelSpec {
                    agent_name: "root".into(),
                    prompt,
                    model,
                    max_turns,
                    workspace,
                    events_file: events.clone(),
                    events_dir: kit::events_dir(&events),
                    server_tools,
                    search: web_search,
                    depth: 0,
                    parent_run_id: None,
                    run_id: String::new(),
                    child_mode: std::env::var("GROKA_CHILD_MODE")
                        .unwrap_or_else(|_| "grok".into()),
                    reasoning_effort: reasoning,
                    knobs: None,
                    inbox,
                    images: Vec::new(),
                    ask: None,
                    context_window,
                    cancel: None,
                    skills: None,
                    task: hub.clone(),
                    result_schema: None,
                    workflows: true,
                    hold_for_workflows: true,
                },
            )
            .await;
            if let Some(hub) = &hub {
                let s = hub.snapshot();
                eprintln!("task: {} ({} proxy message(s)) {}", s.phase.label(), s.rounds, s.review_note);
            }
            let outcome = outcome?;
            println!("{}", outcome.text);
            for (i, u) in outcome.cache_turns.iter().enumerate() {
                eprintln!(
                    "turn {} cache {}/{} ({:.0}%)",
                    i + 1,
                    u.cached_tokens,
                    u.input_tokens,
                    u.rate() * 100.0
                );
            }
            if outcome.compacted > 0 {
                eprintln!("compacted {} time(s)", outcome.compacted);
            }
            eprintln!(
                "run {} finished in {} turn(s); events -> {}",
                outcome.run_id,
                outcome.turns,
                events.display()
            );
        }
        Some(Command::Worker {
            name,
            depth,
            parent_run,
            run_id,
            listen,
            events,
            mode,
            workspace,
            model,
            max_turns,
            reasoning,
            search,
            result_schema,
            lifeline,
            api,
        }) => {
            let result_schema = match result_schema {
                Some(path) => {
                    let text = std::fs::read_to_string(&path)?;
                    Some(serde_json::from_str::<serde_json::Value>(&text)?)
                }
                None => None,
            };
            let (_, model) = boot_provider(api, model, false)?;
            worker::run_worker(WorkerConfig {
                name,
                depth,
                parent_run_id: parent_run,
                run_id,
                listen,
                events,
                mode: WorkerMode::parse(&mode),
                workspace: match workspace {
                    Some(p) => p,
                    None => std::env::current_dir()?,
                },
                model,
                max_turns,
                reasoning_effort: reasoning,
                search,
                result_schema,
            }, lifeline)
            .await?;
        }
    }
    Ok(())
}
