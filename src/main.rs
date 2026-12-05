/// Like `std::println!`, but returns the write error from the enclosing
/// function instead of panicking, so that a closed pipe (`| head`) ends the
/// program quietly. Defined before the modules so that they use it too.
macro_rules! println {
    () => {
        println!("")
    };
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        writeln!(std::io::stdout(), $($arg)*)?
    }};
}

mod db;
mod fts;
mod import;

use anyhow::{bail, Context, Result};
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{generate, Shell};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "claude-vault")]
#[command(about = "Archive Claude Code conversations into SQLite with FTS5 full-text search")]
#[command(version)]
struct Cli {
    /// Path to the SQLite database file
    #[arg(long, env = "CLAUDE_VAULT_DB")]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Import all JSONL files from ~/.claude/projects/
    Import {
        /// Path to Claude config directory (default: ~/.claude)
        #[arg(long)]
        claude_dir: Option<PathBuf>,
    },
    /// Import a single JSONL session file
    ImportFile {
        /// Path to the JSONL file
        path: PathBuf,
        /// Project name
        #[arg(long)]
        project: Option<String>,
    },
    /// Search conversations using full-text search
    Search {
        /// Search query (FTS5 syntax)
        query: String,
        /// Maximum number of results
        #[arg(short, long, default_value = "10")]
        limit: usize,
        /// Filter by project name (substring match)
        #[arg(short, long)]
        project: Option<String>,
        /// Filter by role (user or assistant)
        #[arg(short, long)]
        role: Option<String>,
        /// Only show results from this date on, in UTC (YYYY-MM-DD or a
        /// date-time such as 2024-01-01T09:00:00Z)
        #[arg(long, value_name = "DATE", value_parser = parse_date_bound)]
        since: Option<String>,
        /// Only show results up to this date, in UTC; YYYY-MM-DD includes the
        /// whole day (or a date-time such as 2024-12-31T18:00:00Z)
        #[arg(long, value_name = "DATE", value_parser = parse_date_bound)]
        until: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Include tool_use lines in results (hidden by default)
        #[arg(long)]
        include_tools: bool,
    },
    /// Export a session in various formats
    Export {
        /// Session ID or prefix (e.g. "47cf1f2e")
        #[arg(required_unless_present = "last")]
        session_id: Option<String>,
        /// Export the Nth most recent session (1 = latest, 2 = second latest, ...)
        #[arg(long, default_missing_value = "1", num_args = 0..=1, value_name = "N")]
        last: Option<usize>,
        /// Output format
        #[arg(short, long, default_value = "markdown")]
        format: ExportFormat,
    },
    /// List sessions
    List {
        /// Number of sessions to show (0 = all)
        #[arg(short = 'n', long, default_value = "20")]
        limit: usize,
        /// Filter by project name (substring match)
        #[arg(short, long)]
        project: Option<String>,
        /// Only show sessions started from this date on, in UTC (YYYY-MM-DD
        /// or a date-time such as 2024-01-01T09:00:00Z)
        #[arg(long, value_name = "DATE", value_parser = parse_date_bound)]
        since: Option<String>,
        /// Only show sessions started up to this date, in UTC; YYYY-MM-DD
        /// includes the whole day (or a date-time such as 2024-12-31T18:00:00Z)
        #[arg(long, value_name = "DATE", value_parser = parse_date_bound)]
        until: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Delete a session and all its messages
    Delete {
        /// Session ID or prefix
        session_id: String,
        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Show database statistics
    Stats,
    /// Verify database integrity
    Verify,
    /// Generate shell completions
    Completions {
        /// Shell to generate completions for
        shell: Shell,
    },
}

#[derive(Clone, ValueEnum)]
enum ExportFormat {
    Markdown,
    Json,
    Text,
}

/// Check a `--since`/`--until` value. Stored timestamps are UTC strings such
/// as `2024-06-30T12:34:56.789Z` and are compared as strings, so a date is
/// kept as `YYYY-MM-DD` and a date-time is written in that form.
fn parse_date_bound(value: &str) -> Result<String, String> {
    use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};

    if db::is_whole_day(value) {
        return Ok(value.to_string());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Ok(dt
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::AutoSi, true));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(value, format) {
            return Ok(dt.and_utc().to_rfc3339_opts(SecondsFormat::AutoSi, true));
        }
    }
    Err("expected YYYY-MM-DD or a date-time such as 2024-06-30T12:00:00Z (UTC)".to_string())
}

fn format_project_name(raw: &str) -> String {
    db::format_project_name(raw)
}

/// Remove lines that start with `[tool_use: ` from content.
fn strip_tool_lines(content: &str) -> String {
    content
        .lines()
        .filter(|line| !line.starts_with("[tool_use: "))
        .collect::<Vec<_>>()
        .join("\n")
}

fn default_db_path() -> Result<PathBuf> {
    let data_dir = dirs::data_dir().context("Could not determine data directory")?;
    let vault_dir = data_dir.join("claude-vault");
    std::fs::create_dir_all(&vault_dir)?;
    Ok(vault_dir.join("vault.db"))
}

fn default_claude_dir() -> Result<PathBuf> {
    let home = dirs::home_dir().context("Could not determine home directory")?;
    Ok(home.join(".claude"))
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    // Handle completions before opening DB (no DB needed)
    if let Commands::Completions { shell } = &cli.command {
        let mut cmd = Cli::command();
        let mut script = Vec::new();
        generate(*shell, &mut cmd, "claude-vault", &mut script);
        std::io::Write::write_all(&mut std::io::stdout(), &script)?;
        return Ok(());
    }

    let db_path = match cli.db {
        Some(p) => p,
        None => default_db_path()?,
    };

    let conn = db::open_db(&db_path)?;

    match cli.command {
        Commands::Import { claude_dir } => {
            let claude_dir = match claude_dir {
                Some(d) => d,
                None => default_claude_dir()?,
            };
            import::import_all(&conn, &claude_dir)?;
        }
        Commands::ImportFile { path, project } => {
            let project = project.unwrap_or_else(|| "unknown".to_string());
            let stats = import::import_jsonl_file(&conn, &path, &project)?;
            println!(
                "Imported {} messages ({} skipped, {} filtered, {} errors)",
                stats.imported, stats.skipped, stats.filtered, stats.errors
            );
        }
        Commands::Search {
            query,
            limit,
            project,
            role,
            since,
            until,
            json,
            include_tools,
        } => {
            let filter = db::SearchFilter {
                project: project.as_deref(),
                role: role.as_deref(),
                since: since.as_deref(),
                until: until.as_deref(),
            };
            // Unless tools are included, tool_use lines are removed and hits
            // left with nothing else are skipped without using up the limit.
            let results = db::search_with(&conn, &query, limit, &filter, |r| {
                if include_tools {
                    return true;
                }
                r.content = strip_tool_lines(&r.content);
                !r.content.trim().is_empty()
            })?;
            if json {
                let json_results: Vec<serde_json::Value> = results
                    .iter()
                    .map(|r| {
                        serde_json::json!({
                            "session_id": r.session_id,
                            "project": format_project_name(&r.project),
                            "role": r.role,
                            "content": r.content,
                            "timestamp": r.timestamp,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&json_results)?);
                return Ok(());
            }
            if results.is_empty() {
                println!("No results found.");
                return Ok(());
            }
            for (i, r) in results.iter().enumerate() {
                if i > 0 {
                    println!("---");
                }
                let project = format_project_name(&r.project);
                println!(
                    "[{}] {} | {} | {}",
                    r.role,
                    project,
                    r.session_id,
                    r.timestamp.as_deref().unwrap_or("unknown")
                );
                let content: String = if r.content.chars().count() > 300 {
                    let truncated: String = r.content.chars().take(300).collect();
                    format!("{truncated}...")
                } else {
                    r.content.clone()
                };
                println!("{}", content);
            }
        }
        Commands::Export {
            session_id,
            last,
            format,
        } => {
            let resolved_id = match (session_id, last) {
                (_, Some(0)) => bail!("--last must be at least 1"),
                (_, Some(n)) => db::nth_recent_session_id(&conn, n.saturating_sub(1))?,
                (Some(prefix), None) => db::resolve_session_id(&conn, &prefix)?,
                (None, None) => bail!("Specify a session ID or use --last"),
            };
            let messages = db::get_session_messages(&conn, &resolved_id)?;
            if messages.is_empty() {
                bail!("No messages found for session: {resolved_id}");
            }
            let session_id = &resolved_id;
            let project = format_project_name(&messages[0].project);
            match format {
                ExportFormat::Markdown => {
                    println!("# Session: {session_id}");
                    println!("**Project:** {project}  ");
                    if let Some(ts) = &messages[0].timestamp {
                        println!("**Started:** {ts}  ");
                    }
                    println!();
                    for m in &messages {
                        let role_label = match m.role.as_str() {
                            "user" => "User",
                            "assistant" => "Assistant",
                            _ => &m.role,
                        };
                        println!("## {role_label}");
                        if let Some(ts) = &m.timestamp {
                            println!("*{ts}*\n");
                        }
                        println!("{}\n", m.content);
                    }
                }
                ExportFormat::Json => {
                    let json_messages: Vec<serde_json::Value> = messages
                        .iter()
                        .map(|m| {
                            serde_json::json!({
                                "role": m.role,
                                "content": m.content,
                                "timestamp": m.timestamp,
                            })
                        })
                        .collect();
                    let output = serde_json::json!({
                        "session_id": session_id,
                        "project": project,
                        "messages": json_messages,
                    });
                    println!("{}", serde_json::to_string_pretty(&output)?);
                }
                ExportFormat::Text => {
                    println!("Session: {session_id}");
                    println!("Project: {project}");
                    println!();
                    for m in &messages {
                        let ts = m.timestamp.as_deref().unwrap_or("");
                        println!("[{}] {} {}", m.role, ts, m.content);
                        println!();
                    }
                }
            }
        }
        Commands::List {
            limit,
            project,
            since,
            until,
            json,
        } => {
            let limit = if limit == 0 { usize::MAX } else { limit };
            let sessions = db::list_sessions(
                &conn,
                limit,
                project.as_deref(),
                since.as_deref(),
                until.as_deref(),
            )?;
            if json {
                let json_sessions: Vec<serde_json::Value> = sessions
                    .iter()
                    .map(|s| {
                        serde_json::json!({
                            "session_id": s.session_id,
                            "project": format_project_name(&s.project),
                            "started_at": s.started_at,
                            "message_count": s.message_count,
                            "first_user_message": s.first_user_message,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&json_sessions)?);
                return Ok(());
            }
            if sessions.is_empty() {
                println!("No sessions found.");
                return Ok(());
            }
            println!(
                "{:<10} {:<22} {:>5}  {:<25} PREVIEW",
                "ID", "DATE", "MSGS", "PROJECT"
            );
            println!("{}", "-".repeat(100));
            for s in &sessions {
                let ts = s
                    .started_at
                    .as_deref()
                    .unwrap_or("unknown")
                    .get(..19)
                    .unwrap_or("unknown");
                let short_id = &s.session_id[..8.min(s.session_id.len())];
                let project = format_project_name(&s.project);
                let project_display: String = if project.chars().count() > 25 {
                    project.chars().take(22).collect::<String>() + "..."
                } else {
                    project
                };
                let preview = s
                    .first_user_message
                    .as_deref()
                    .unwrap_or("")
                    .replace('\n', " ");
                let preview: String = if preview.chars().count() > 50 {
                    preview.chars().take(50).collect::<String>() + "..."
                } else {
                    preview
                };
                println!(
                    "{:<10} {:<22} {:>5}  {:<25} {}",
                    short_id, ts, s.message_count, project_display, preview
                );
            }
            println!("\nExport: claude-vault export <ID>");
        }
        Commands::Delete { session_id, yes } => {
            let resolved_id = db::resolve_session_id(&conn, &session_id)?;
            let messages = db::get_session_messages(&conn, &resolved_id)?;
            let msg_count = messages.len();
            let project = messages
                .first()
                .map(|m| format_project_name(&m.project))
                .unwrap_or_default();

            if !yes {
                eprintln!("Delete session {resolved_id} ({project}, {msg_count} messages)? [y/N] ");
                let mut input = String::new();
                std::io::stdin().read_line(&mut input)?;
                if !input.trim().eq_ignore_ascii_case("y") {
                    println!("Aborted.");
                    return Ok(());
                }
            }

            let deleted = db::delete_session(&conn, &resolved_id)?;
            println!("Deleted session {resolved_id} ({deleted} messages removed)");
        }
        Commands::Stats => {
            let (sessions, messages) = db::stats(&conn)?;
            println!("Database: {}", db_path.display());
            println!("Sessions: {}", sessions);
            println!("Messages: {}", messages);
        }
        Commands::Verify => {
            db::verify(&conn)?;
        }
        Commands::Completions { .. } => unreachable!(),
    }

    Ok(())
}

/// Whether the error comes from writing to a pipe whose reader has exited.
fn is_broken_pipe(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

fn main() {
    if let Err(e) = run() {
        if is_broken_pipe(&e) {
            return;
        }
        eprintln!("Error: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_date_bound_accepts_dates_and_date_times() {
        assert_eq!(parse_date_bound("2026-12-03").unwrap(), "2026-12-03");
        assert_eq!(
            parse_date_bound("2026-12-03T23:59:59Z").unwrap(),
            "2026-12-03T23:59:59Z"
        );
        assert_eq!(
            parse_date_bound("2026-12-03T05:08:16.651Z").unwrap(),
            "2026-12-03T05:08:16.651Z"
        );
        assert_eq!(
            parse_date_bound("2026-12-03T09:00:00+09:00").unwrap(),
            "2026-12-03T00:00:00Z"
        );
        assert_eq!(
            parse_date_bound("2026-12-03T23:59:59").unwrap(),
            "2026-12-03T23:59:59Z"
        );
        assert_eq!(
            parse_date_bound("2026-12-03T23:59").unwrap(),
            "2026-12-03T23:59:00Z"
        );
    }

    #[test]
    fn test_parse_date_bound_rejects_other_forms() {
        for value in [
            "yesterday",
            "1 week ago",
            "7d",
            "2026-12-1",
            "2026/12/01",
            "12-01",
            "2026-13-01",
            "2026-02-30",
            "20261201",
            "",
        ] {
            assert!(parse_date_bound(value).is_err(), "{value}");
        }
    }

    #[test]
    fn test_date_options_are_checked_on_the_command_line() {
        for sub in ["search", "list"] {
            let mut args = vec!["claude-vault", sub];
            if sub == "search" {
                args.push("q");
            }
            let ok = [
                &args[..],
                &["--since", "2026-12-03", "--until", "2026-12-03"],
            ]
            .concat();
            assert!(Cli::try_parse_from(ok).is_ok());
            let bad = [&args[..], &["--until", "yesterday"]].concat();
            let err = Cli::try_parse_from(bad).err().unwrap().to_string();
            assert!(err.contains("YYYY-MM-DD"), "{err}");
        }
    }

    #[test]
    fn test_is_broken_pipe() {
        let pipe = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        assert!(is_broken_pipe(&anyhow::Error::from(pipe)));
        let pipe = std::io::Error::from(std::io::ErrorKind::BrokenPipe);
        assert!(is_broken_pipe(
            &anyhow::Error::from(pipe).context("exporting")
        ));
        let other = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(!is_broken_pipe(&anyhow::Error::from(other)));
        assert!(!is_broken_pipe(&anyhow::anyhow!("Broken pipe")));
    }

    #[test]
    fn test_strip_tool_lines_removes_tool_use() {
        let input = "Here is my plan\n[tool_use: Edit] {\"file\":\"foo.rs\"}\nDone editing.";
        assert_eq!(strip_tool_lines(input), "Here is my plan\nDone editing.");
    }

    #[test]
    fn test_strip_tool_lines_preserves_plain_text() {
        let input = "Just a normal message\nwith multiple lines";
        assert_eq!(strip_tool_lines(input), input);
    }

    #[test]
    fn test_strip_tool_lines_all_tools_becomes_empty() {
        let input = "[tool_use: Bash] {\"command\":\"ls\"}\n[tool_use: Edit] {\"file\":\"x\"}";
        assert_eq!(strip_tool_lines(input), "");
    }

    #[test]
    fn test_strip_tool_lines_preserves_brackets_in_text() {
        let input = "Use [this] syntax for arrays\n[tool_use: Write] {\"file\":\"x\"}\nEnd";
        assert_eq!(strip_tool_lines(input), "Use [this] syntax for arrays\nEnd");
    }

    #[test]
    fn test_strip_tool_lines_empty_input() {
        assert_eq!(strip_tool_lines(""), "");
    }

    #[test]
    fn test_strip_tool_lines_single_tool_line() {
        let input = "[tool_use: Bash] {\"command\":\"cargo test\"}";
        assert_eq!(strip_tool_lines(input), "");
    }
}
