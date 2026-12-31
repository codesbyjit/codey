use std::io::{self, Write};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use tokio::sync::mpsc;

use codey::{
    agent::prompt::build_system_prompt,
    agent::skills::{self, Skill},
    agent::{checkpoint, instructions, subagent, AgentEvent, Limits, Session},
    config::ConfirmationMode,
    provider::create_provider,
    tools::{builtin_registry, ToolRegistry},
    tui::commands::HeadlessInput,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    match args.first().map(String::as_str) {
        Some("setup") => {
            setup()?;
            return Ok(());
        }
        Some("--help") | Some("-h") | Some("help") => {
            print_help();
            return Ok(());
        }
        Some("--version") | Some("-v") => {
            println!("codey {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(other) if other.starts_with('-') => {
            eprintln!("Unknown flag: {other}");
            print_help();
            return Ok(());
        }
        _ => {}
    }

    if args.is_empty() {
        codey::tui::run().await?;
        return Ok(());
    }

    let prompt = args.join(" ");
    match HeadlessInput::parse(&prompt) {
        HeadlessInput::History(words) => return history(&words),
        HeadlessInput::Refused(message) => {
            eprintln!("{message}");
            std::process::exit(1);
        }
        HeadlessInput::Task => {}
    }
    run_headless(&prompt).await?;

    Ok(())
}

/// `codey /undo [force]` and `codey /diff`, on the current directory.
fn history(words: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let workspace = std::env::current_dir()?;
    let result = match words {
        ["/undo"] => checkpoint::undo(&workspace, false).map(|undone| undone.message),
        ["/undo", "force"] => checkpoint::undo(&workspace, true).map(|undone| undone.message),
        ["/diff"] => checkpoint::diff(&workspace),
        _ => Err("Usage: codey /undo [force], or codey /diff".into()),
    };
    match result {
        // Not `println!`, which panics when a pager closes the pipe early.
        Ok(message) => {
            let _ = writeln!(io::stdout(), "{}", message.trim_end());
        }
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(1);
        }
    }
    Ok(())
}

/// The system prompt, and the user's message for the session.
fn prepare_run(
    registry: &ToolRegistry,
    instructions: &str,
    skills: &[Skill],
    input: &str,
) -> (String, String) {
    let mut tool_defs = registry.definitions();
    tool_defs.push(subagent::delegate_definition());
    let summaries = skills::summaries(skills);
    let used = skills::for_input(skills, input);
    let mut prompt = build_system_prompt(&tool_defs, instructions, &summaries);
    prompt.push_str(&used.instructions);
    (prompt, used.message)
}

async fn run_headless(prompt: &str) -> Result<(), Box<dyn std::error::Error>> {
    let config = codey::config::Config::load()?;
    let provider = create_provider(&config)?;
    let registry = builtin_registry();

    let workspace = config.workspace_path();
    let instructions = instructions::discover_instructions(&workspace);
    let discovered = skills::discover_skills(&workspace);
    let (system_prompt, message) = prepare_run(&registry, &instructions, &discovered, prompt);

    let mut session = Session::with_limits(Limits::from(&config));
    session.add_user_message(message);

    let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();

    let printer = tokio::spawn(async move {
        let mut pending = String::new();
        while let Some(event) = rx.recv().await {
            match event {
                AgentEvent::AssistantText(t) => {
                    pending.push_str(&t);
                }
                AgentEvent::ClearAssistant => {
                    pending.clear();
                }
                AgentEvent::ToolCall { name, .. } => {
                    pending.clear();
                    println!("\n[tool] {name}");
                }
                AgentEvent::ToolResult {
                    output, is_error, ..
                } => {
                    if is_error {
                        eprintln!("[tool error] {output}");
                    } else {
                        eprintln!("[tool result]\n{output}");
                    }
                }
                AgentEvent::Finished(text) => {
                    let clean = codey::provider::clean_answer(&text);
                    if !clean.is_empty() {
                        println!("{clean}");
                    }
                }
                AgentEvent::Error(e) => {
                    eprintln!("\nerror: {e}");
                }
                AgentEvent::Status(s) => {
                    eprintln!("[{s}]");
                }
                AgentEvent::Notice(s) => {
                    eprintln!("{s}");
                }
                _ => {}
            }
        }
    });

    let turn = checkpoint::begin_turn(&session.workspace(), prompt, &tx).await;
    let result = codey::agent::run_agent(
        &mut session,
        &provider,
        &registry,
        &system_prompt,
        &tx,
        config.confirmation_mode,
        // Headless: nobody is there to answer, so no mode asks.
        true,
        0,
        Arc::new(AtomicUsize::new(0)),
        None,
    )
    .await;

    checkpoint::end_turn(turn, &tx).await;
    drop(tx);
    let _ = printer.await;

    match result {
        Ok(_answer) => {
            let _ = session.save();
        }
        Err(e) => {
            eprintln!("\nCodey failed: {e}");
            std::process::exit(1);
        }
    }

    Ok(())
}

fn setup() -> Result<(), Box<dyn std::error::Error>> {
    println!();
    println!("Codey Setup");
    println!("───────────");
    println!();

    let provider = ask("Provider [openrouter]", "openrouter")?;
    let api_key = ask("API key", "")?;
    if api_key.is_empty() {
        return Err("API key cannot be empty.".into());
    }
    let model = ask("Model [openrouter/free]", "openrouter/free")?;
    let model = if model.is_empty() {
        "openrouter/free".to_string()
    } else {
        model
    };
    let base_url = ask("Base URL (blank for default)", "")?;
    let base_url = if base_url.is_empty() {
        codey::config::default_base_url_for(&provider).to_string()
    } else {
        base_url
    };
    let confirmation_mode = ask("Confirmation mode (manual, auto-safe, auto-all)", "manual")?
        .parse()
        .unwrap_or_else(|e| {
            println!("{e} Using manual.");
            ConfirmationMode::Manual
        });

    let config = codey::config::Config {
        provider,
        api_key,
        model,
        base_url,
        context_window: codey::config::DEFAULT_CONTEXT_WINDOW,
        compact_percent: codey::config::DEFAULT_COMPACT_PERCENT,
        workspace: None,
        confirmation_mode,
    };

    config.save()?;

    println!();
    println!(
        "✓ Configuration saved to {}",
        codey::config::config_display_path()
    );
    println!();
    println!("Codey is ready. Run `codey` to start, or `codey \"your task\"`.");
    println!();

    Ok(())
}

fn ask(name: &str, default: &str) -> Result<String, Box<dyn std::error::Error>> {
    if default.is_empty() {
        print!("{name}: ");
    } else {
        print!("{name} [{default}]: ");
    }
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    let input = input.trim();
    Ok(if input.is_empty() {
        default.to_string()
    } else {
        input.to_string()
    })
}

fn print_help() {
    println!("Codey - a fast terminal coding agent");
    println!();
    println!("Usage:");
    println!("  codey               Launch the interactive TUI");
    println!("  codey \"your task\"    Run a single task and exit");
    println!("  codey /undo [force] Revert the file changes of the last turn here");
    println!("  codey /diff         Show the file changes of the last turn here");
    println!("  codey /review       Review the uncommitted changes, or what you name after it");
    println!("  codey /test-fix     Run the checks, or the command you name, and fix what fails");
    println!("  codey \"/name text\"  Run any other skill");
    println!("  codey setup         Configure providers and API keys");
    println!("  codey --help        Show this help");
    println!("  codey --version     Show version");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invoked_skill_is_in_the_system_prompt_once() {
        let skills = skills::builtins();
        let prepare = |input: &str| prepare_run(&builtin_registry(), "Rules.", &skills, input);
        for skill in &skills {
            let input = format!("/{} src/tools", skill.name);
            assert_eq!(HeadlessInput::parse(&input), HeadlessInput::Task);
            let (prompt, message) = prepare(&input);
            assert_eq!(prompt.matches(&skill.instructions).count(), 1);
            assert_eq!(prompt.matches("SKILL: ").count(), 1);
            assert!(prompt.contains("Rules.") && prompt.contains("read_file"));
            assert!(message.starts_with(&input) && message.contains(&skill.description));
        }
        for input in ["review my changes and fix the tests", "/unknown skill"] {
            let (prompt, message) = prepare(input);
            assert!(!prompt.contains("SKILL: "));
            assert_eq!(message, input);
        }
    }
}
