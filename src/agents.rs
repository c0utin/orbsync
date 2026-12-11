//! `orbsync agents`: makes the other machine's tools available to the agents on this one.
//! Installs the `remote-machine` skill and registers `orbsync mcp` with each agent found.

use anyhow::{Context, Result};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const SKILL: &str = include_str!("../skill/remote-machine/SKILL.md");
const SERVER: &str = "orbsync-remote";

pub fn install() -> Result<()> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let bin = std::env::current_exe()?.canonicalize()?;
    let bin = bin.to_string_lossy();

    // Amp, Codex, OpenCode, and Pi read ~/.agents/skills. Amp also starts the skill's
    // mcp.json server, and shows its tools only once the skill is loaded.
    let dir = home.join(".agents/skills/remote-machine");
    write(&dir.join("SKILL.md"), SKILL)?;
    let mcp = json!({ SERVER: { "command": bin, "args": ["mcp"] } });
    write(&dir.join("mcp.json"), &serde_json::to_string_pretty(&mcp)?)?;
    println!("skill   {}", dir.display());

    if home.join(".claude").is_dir() {
        let dir = home.join(".claude/skills/remote-machine");
        write(&dir.join("SKILL.md"), SKILL)?;
        println!("skill   {}", dir.display());
    }

    // Claude Code and Codex take MCP servers from their own config, not from the skill.
    // Removing first makes this safe to run again, such as after orbsync moves.
    for (agent, remove, add) in [
        (
            "claude",
            vec!["mcp", "remove", "--scope", "user", SERVER],
            vec!["mcp", "add", "--scope", "user", SERVER, "--", &bin, "mcp"],
        ),
        (
            "codex",
            vec!["mcp", "remove", SERVER],
            vec!["mcp", "add", SERVER, "--", &bin, "mcp"],
        ),
    ] {
        if Command::new(agent).arg("--version").output().is_err() {
            continue;
        }
        let _ = Command::new(agent).args(&remove).output();
        match Command::new(agent).args(&add).output() {
            Ok(o) if o.status.success() => println!("mcp     {agent}: {SERVER}"),
            Ok(o) => eprintln!(
                "mcp     {agent}: failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            ),
            Err(e) => eprintln!("mcp     {agent}: failed: {e}"),
        }
    }
    Ok(())
}

fn write(path: &Path, text: &str) -> Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, text).with_context(|| format!("write {}", path.display()))
}
