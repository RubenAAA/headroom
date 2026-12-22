//! `headroom board` — the local fleet coordination board.
//!
//! One SQLite file shared by every agent of a fleet: tasks with atomic
//! claims and leases, a task tree anyone can split, and one append-only
//! event log read with a single cursor. Agents run this from the shell they
//! already have; no server, no network.
//!
//! The fleet sets `HEADROOM_FLEET_BOARD` to one absolute path and
//! `HEADROOM_AGENT_ID` per agent (the launcher already owns both), so no
//! command needs to repeat them.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use headroom_proxy::board::{Board, Event, Task};

#[derive(Args)]
pub struct BoardArgs {
    /// Board database file. One absolute path shared by the whole fleet.
    #[arg(
        long,
        global = true,
        env = "HEADROOM_FLEET_BOARD",
        default_value = ".fleet/board.db"
    )]
    db: PathBuf,
    /// Agent id for commands that act as one.
    #[arg(long, global = true, env = "HEADROOM_AGENT_ID", default_value = "")]
    agent: String,
    #[command(subcommand)]
    command: BoardCommand,
}

#[derive(Subcommand)]
enum BoardCommand {
    /// Create the board file (opening it does this anyway).
    Init,
    /// Add a task, optionally under a parent.
    Add {
        /// Parent task id.
        #[arg(long)]
        parent: Option<i64>,
        /// What completing it means.
        #[arg(long)]
        statement: Option<String>,
        /// Short title.
        title: String,
    },
    /// List tasks.
    List {
        /// Only this status (open, claimed, done, blocked, dropped).
        #[arg(long)]
        status: Option<String>,
        /// Indent children under their parent.
        #[arg(long)]
        tree: bool,
    },
    /// Show one task with its children and recent events.
    Show {
        /// Task id.
        task: i64,
    },
    /// Claim a task, or the lowest-id open one, under a lease.
    Claim {
        /// Task id. Omit to take the next open task.
        #[arg(long)]
        task: Option<i64>,
        /// Lease length in seconds.
        #[arg(long, default_value_t = 1800)]
        lease_secs: i64,
    },
    /// Extend a lease you hold.
    Renew {
        /// Task id.
        #[arg(long)]
        task: i64,
        /// New lease length in seconds.
        #[arg(long, default_value_t = 1800)]
        lease_secs: i64,
    },
    /// Drop a claim back to the pool.
    Release {
        /// Task id.
        #[arg(long)]
        task: i64,
    },
    /// Land a task with evidence.
    Done {
        /// Task id.
        #[arg(long)]
        task: i64,
        /// What was checked: commit, test output, verifier verdict.
        #[arg(long)]
        evidence: String,
    },
    /// Split a task into a child.
    Split {
        /// Parent task id.
        #[arg(long)]
        task: i64,
        /// Child statement.
        #[arg(long)]
        statement: Option<String>,
        /// Child title.
        title: String,
    },
    /// Append a note, optionally to a task.
    Note {
        /// Task id.
        #[arg(long)]
        task: Option<i64>,
        /// The note.
        body: String,
    },
    /// Broadcast to the fleet.
    Announce {
        /// The announcement.
        body: String,
    },
    /// Print events after a cursor, for cheap polling.
    Digest {
        /// Last event id you have seen (0 = from the start).
        #[arg(long, default_value_t = 0)]
        since: i64,
        /// Only this kind (note, announce, claim, split, landed, release).
        #[arg(long)]
        kind: Option<String>,
        /// Maximum events.
        #[arg(long, default_value_t = 200)]
        limit: usize,
    },
    /// Add spend to a task's ledger.
    Cost {
        /// Task id.
        #[arg(long)]
        task: i64,
        /// Dollars to add.
        #[arg(long)]
        usd: f64,
    },
    /// Record a difficulty vote on a task.
    Rate {
        /// Task id.
        #[arg(long)]
        task: i64,
        /// 1 (trivial) to 5 (needs the whole team).
        #[arg(long, value_parser = clap::value_parser!(i64).range(1..=5))]
        difficulty: i64,
    },
    /// Expire stale leases.
    Reap,
    /// Counts by status.
    Status,
}

pub fn run(args: BoardArgs) -> Result<(), Box<dyn Error>> {
    let mut board = Board::open(&args.db)?;
    let agent = args.agent.trim().to_string();
    let now = board.now()?;
    match args.command {
        BoardCommand::Init => {
            println!("board at {}", args.db.display());
        }
        BoardCommand::Add {
            parent,
            statement,
            title,
        } => {
            let id = board.add_task(parent, &title, statement.as_deref())?;
            println!("#{id} {title}");
        }
        BoardCommand::List { status, tree } => {
            let tasks = board.tasks(status.as_deref())?;
            if tree {
                print_tree(&tasks, now);
            } else {
                for task in &tasks {
                    println!("{}", task_line(task, now));
                }
            }
        }
        BoardCommand::Show { task } => {
            let Some(found) = board.task(task)? else {
                return Err(format!("no task {task}").into());
            };
            println!("{}", task_line(&found, now));
            if let Some(statement) = &found.statement {
                println!("  statement: {statement}");
            }
            if let Some(evidence) = &found.evidence {
                println!("  evidence: {evidence}");
            }
            let children = board.children(task)?;
            if !children.is_empty() {
                println!("  children:");
                for child in &children {
                    println!("    {}", task_line(child, now));
                }
            }
            let events = board.task_events(task, 20)?;
            if !events.is_empty() {
                println!("  recent events:");
                for event in events.iter().rev() {
                    println!("    {}", event_line(event));
                }
            }
        }
        BoardCommand::Claim { task, lease_secs } => {
            let agent = agent_or_err(&agent)?;
            match board.claim(agent, task, lease_secs)? {
                Some(claimed) => println!("claimed {}", task_line(&claimed, now)),
                None => println!("nothing to claim"),
            }
        }
        BoardCommand::Renew { task, lease_secs } => {
            let agent = agent_or_err(&agent)?;
            if board.renew(agent, task, lease_secs)? {
                println!("renewed #{task} for {lease_secs}s");
            } else {
                println!("not yours: #{task}");
            }
        }
        BoardCommand::Release { task } => {
            let agent = agent_or_err(&agent)?;
            if board.release(agent, task)? {
                println!("released #{task}");
            } else {
                println!("nothing to release: #{task}");
            }
        }
        BoardCommand::Done { task, evidence } => {
            let agent = agent_or_err(&agent)?;
            if evidence.trim().is_empty() {
                return Err("--evidence cannot be empty".into());
            }
            if board.done(agent, task, &evidence)? {
                println!("landed #{task}");
            } else {
                println!("not yours: #{task}");
            }
        }
        BoardCommand::Split {
            task,
            statement,
            title,
        } => {
            let agent = agent_or_err(&agent)?;
            let id = board.split(agent, task, &title, statement.as_deref())?;
            println!("#{id} {title} (child of #{task})");
        }
        BoardCommand::Note { task, body } => {
            let agent = agent_or_err(&agent)?;
            let id = board.note(agent, task, &body)?;
            println!("note {id}");
        }
        BoardCommand::Announce { body } => {
            let agent = agent_or_err(&agent)?;
            let id = board.announce(agent, &body)?;
            println!("announce {id}");
        }
        BoardCommand::Digest { since, kind, limit } => {
            for event in board.digest(since, kind.as_deref(), limit)? {
                println!("{}", event_line(&event));
            }
        }
        BoardCommand::Cost { task, usd } => {
            if board.add_cost(task, usd)? {
                let cost = board.task(task)?.map(|t| t.cost_usd).unwrap_or_default();
                println!("#{task} ${cost:.4}");
            } else {
                println!("no task {task}");
            }
        }
        BoardCommand::Rate { task, difficulty } => {
            if board.rate(task, difficulty)? {
                println!("#{task} difficulty {difficulty}");
            } else {
                println!("no task {task}");
            }
        }
        BoardCommand::Reap => {
            println!("reaped {}", board.reap()?);
        }
        BoardCommand::Status => {
            let counts = board.status()?;
            if counts.by_status.is_empty() {
                println!("empty board");
            }
            for (status, count) in counts.by_status {
                println!("{status:8} {count}");
            }
            if counts.expired_leases > 0 {
                println!("expired leases: {} (run reap)", counts.expired_leases);
            }
        }
    }
    Ok(())
}

fn agent_or_err(agent: &str) -> Result<&str, Box<dyn Error>> {
    if agent.is_empty() {
        Err("set --agent or HEADROOM_AGENT_ID".into())
    } else {
        Ok(agent)
    }
}

fn task_line(task: &Task, now: i64) -> String {
    let mut line = format!("#{} [{}] {}", task.id, task.status, task.title);
    if let Some(owner) = &task.owner {
        line.push_str(&format!(" @{owner}"));
        if let Some(left) = task.lease_remaining(now) {
            if left >= 0 {
                line.push_str(&format!(" lease {}s", left));
            } else {
                line.push_str(" lease EXPIRED");
            }
        }
    }
    if task.cost_usd > 0.0 {
        line.push_str(&format!(" ${:.2}", task.cost_usd));
    }
    if let Some(difficulty) = task.difficulty {
        line.push_str(&format!(" d{difficulty}"));
    }
    line
}

fn event_line(event: &Event) -> String {
    let task = event
        .task_id
        .map(|id| format!(" #{id}"))
        .unwrap_or_default();
    format!(
        "[{}] {} {}{}: {}",
        event.id, event.kind, event.agent, task, event.body
    )
}

/// Print roots with their descendants indented. Tasks whose parent is not
/// in the list (filtered out by status) print as roots.
fn print_tree(tasks: &[Task], now: i64) {
    let ids: std::collections::HashSet<i64> = tasks.iter().map(|task| task.id).collect();
    let mut children: HashMap<i64, Vec<&Task>> = HashMap::new();
    let mut roots: Vec<&Task> = Vec::new();
    for task in tasks {
        match task.parent_id.filter(|parent| ids.contains(parent)) {
            Some(parent) => children.entry(parent).or_default().push(task),
            None => roots.push(task),
        }
    }
    fn walk(
        task: &Task,
        depth: usize,
        children: &HashMap<i64, Vec<&Task>>,
        now: i64,
        seen: &mut std::collections::HashSet<i64>,
    ) {
        if !seen.insert(task.id) {
            return; // cycle guard: a hand-edited board should not hang the CLI
        }
        println!("{}{}", "  ".repeat(depth), task_line(task, now));
        if let Some(kids) = children.get(&task.id) {
            for kid in kids {
                walk(kid, depth + 1, children, now, seen);
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    for root in roots {
        walk(root, 0, &children, now, &mut seen);
    }
    // A hand-edited board can hold a pure cycle (every parent present, no
    // root). The walk guards against hanging; this makes sure those nodes
    // are still shown instead of vanishing from the listing.
    for task in tasks {
        if !seen.contains(&task.id) {
            walk(task, 0, &children, now, &mut seen);
        }
    }
}
