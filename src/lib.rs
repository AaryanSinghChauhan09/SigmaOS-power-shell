#![forbid(unsafe_code)]
//! PowerShell-like command interpreter for SigmaOS.
//!
//! Implements the cmdlet pattern, pipeline execution (each stage receives
//! the previous stage's output), `$variable` expansion, and a small set of
//! real cmdlets backed by `/proc`, the filesystem, and the shell `date`.
//! Dependency-free.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// Errors for PowerShell operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerShellError {
    ParseError(String),
    CmdletNotFound(String),
    PipelineError(String),
    EmptyCommand,
    Io(String),
}

impl fmt::Display for PowerShellError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ParseError(m) => write!(f, "parse error: {m}"),
            Self::CmdletNotFound(c) => write!(f, "cmdlet not found: {c}"),
            Self::PipelineError(m) => write!(f, "pipeline error: {m}"),
            Self::EmptyCommand => write!(f, "empty command"),
            Self::Io(m) => write!(f, "i/o error: {m}"),
        }
    }
}

impl std::error::Error for PowerShellError {}

// ============================================================================
// ENVIRONMENT — cwd + variables shared by cmdlets
// ============================================================================

/// Mutable interpreter state shared by all cmdlets.
#[derive(Debug, Default)]
pub struct PsEnv {
    cwd: Mutex<PathBuf>,
    vars: Mutex<HashMap<String, String>>,
}

impl PsEnv {
    pub fn new() -> Self {
        Self {
            cwd: Mutex::new(std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))),
            vars: Mutex::new(HashMap::new()),
        }
    }

    pub fn cwd(&self) -> PathBuf {
        self.cwd.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_cwd(&self, dir: PathBuf) {
        *self.cwd.lock().unwrap_or_else(|e| e.into_inner()) = dir;
    }

    pub fn get_var(&self, name: &str) -> Option<String> {
        self.vars
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    pub fn set_var(&self, name: &str, value: String) {
        self.vars
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_string(), value);
    }

    pub fn vars(&self) -> Vec<(String, String)> {
        let mut v: Vec<_> = self
            .vars
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        v.sort();
        v
    }
}

// ============================================================================
// CMDLET TRAIT + IMPLEMENTATIONS
// ============================================================================

/// Cmdlet trait for command execution.
///
/// `input` is the output of the previous pipeline stage (empty for the
/// first stage); the return value becomes this stage's output.
pub trait Cmdlet: std::fmt::Debug {
    fn name(&self) -> &str;
    fn execute(&self, args: &[String], env: &PsEnv, input: &str)
        -> Result<String, PowerShellError>;
}

fn resolve(cwd: &Path, p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() {
        pb
    } else {
        cwd.join(pb)
    }
}

/// `Get-Process [filter]` — process table from /proc.
#[derive(Debug)]
pub struct GetProcess;
impl Cmdlet for GetProcess {
    fn name(&self) -> &str {
        "Get-Process"
    }
    fn execute(
        &self,
        args: &[String],
        _env: &PsEnv,
        _input: &str,
    ) -> Result<String, PowerShellError> {
        let filter = args.first().map(|s| s.to_lowercase());
        let mut rows = Vec::new();
        let Ok(rd) = std::fs::read_dir("/proc") else {
            return Err(PowerShellError::Io("cannot read /proc".into()));
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let comm = std::fs::read_to_string(e.path().join("comm"))
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if let Some(f) = &filter {
                if !comm.to_lowercase().contains(f.as_str()) && !name.contains(f.as_str()) {
                    continue;
                }
            }
            let state = std::fs::read_to_string(e.path().join("stat"))
                .ok()
                .and_then(|s| {
                    // state is the field after the last ')' (comm may contain spaces/parens)
                    s.rsplit(')')
                        .next()
                        .and_then(|rest| rest.split_whitespace().next())
                        .map(str::to_string)
                })
                .unwrap_or_default();
            rows.push((name.parse::<u32>().unwrap_or(0), comm, state));
        }
        rows.sort_by_key(|r| r.0);
        let mut out = String::from("  PID NAME                 STATE\n");
        for (pid, comm, state) in rows {
            out.push_str(&format!("{pid:>6} {comm:<20} {state}\n"));
        }
        Ok(out)
    }
}

/// `Get-Content <path>` — print a file's contents.
#[derive(Debug)]
pub struct GetContent;
impl Cmdlet for GetContent {
    fn name(&self) -> &str {
        "Get-Content"
    }
    fn execute(
        &self,
        args: &[String],
        env: &PsEnv,
        _input: &str,
    ) -> Result<String, PowerShellError> {
        let Some(p) = args.first() else {
            return Err(PowerShellError::ParseError(
                "Get-Content needs a path".into(),
            ));
        };
        let path = resolve(&env.cwd(), p);
        std::fs::read_to_string(&path)
            .map_err(|e| PowerShellError::Io(format!("{}: {e}", path.display())))
    }
}

/// `Get-ChildItem [path]` — list directory entries.
#[derive(Debug)]
pub struct GetChildItem;
impl Cmdlet for GetChildItem {
    fn name(&self) -> &str {
        "Get-ChildItem"
    }
    fn execute(
        &self,
        args: &[String],
        env: &PsEnv,
        _input: &str,
    ) -> Result<String, PowerShellError> {
        let p = args.first().map(String::as_str).unwrap_or(".");
        let dir = resolve(&env.cwd(), p);
        let mut out = String::new();
        let rd = std::fs::read_dir(&dir)
            .map_err(|e| PowerShellError::Io(format!("{}: {e}", dir.display())))?;
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let ty = if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                "d"
            } else {
                "-"
            };
            out.push_str(&format!("{ty} {}\n", e.file_name().to_string_lossy()));
        }
        Ok(out)
    }
}

/// `Get-Date` — current local time via the system `date`.
#[derive(Debug)]
pub struct GetDate;
impl Cmdlet for GetDate {
    fn name(&self) -> &str {
        "Get-Date"
    }
    fn execute(
        &self,
        _args: &[String],
        _env: &PsEnv,
        _input: &str,
    ) -> Result<String, PowerShellError> {
        let out = Command::new("date")
            .arg("+%Y-%m-%d %H:%M:%S %z")
            .output()
            .map_err(|e| PowerShellError::Io(format!("date: {e}")))?;
        if !out.status.success() {
            return Err(PowerShellError::Io("date failed".into()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string() + "\n")
    }
}

/// `Get-Location` — print the current directory.
#[derive(Debug)]
pub struct GetLocation;
impl Cmdlet for GetLocation {
    fn name(&self) -> &str {
        "Get-Location"
    }
    fn execute(
        &self,
        _args: &[String],
        env: &PsEnv,
        _input: &str,
    ) -> Result<String, PowerShellError> {
        Ok(env.cwd().display().to_string() + "\n")
    }
}

/// `Set-Location <dir>` — change the interpreter's working directory.
#[derive(Debug)]
pub struct SetLocation;
impl Cmdlet for SetLocation {
    fn name(&self) -> &str {
        "Set-Location"
    }
    fn execute(
        &self,
        args: &[String],
        env: &PsEnv,
        _input: &str,
    ) -> Result<String, PowerShellError> {
        let Some(p) = args.first() else {
            return Err(PowerShellError::ParseError(
                "Set-Location needs a path".into(),
            ));
        };
        let dir = resolve(&env.cwd(), p);
        if !dir.is_dir() {
            return Err(PowerShellError::Io(format!(
                "not a directory: {}",
                dir.display()
            )));
        }
        let canon = dir.canonicalize().unwrap_or(dir);
        env.set_cwd(canon.clone());
        Ok(format!("{}\n", canon.display()))
    }
}

/// `Write-Output [text]` — echo args, or the pipeline input when no args.
#[derive(Debug)]
pub struct WriteOutput;
impl Cmdlet for WriteOutput {
    fn name(&self) -> &str {
        "Write-Output"
    }
    fn execute(
        &self,
        args: &[String],
        _env: &PsEnv,
        input: &str,
    ) -> Result<String, PowerShellError> {
        if args.is_empty() {
            Ok(if input.is_empty() {
                "\n".into()
            } else {
                input.to_string()
            })
        } else {
            Ok(args.join(" ") + "\n")
        }
    }
}

/// `Set-Variable <name> <value>` — store a variable.
#[derive(Debug)]
pub struct SetVariable;
impl Cmdlet for SetVariable {
    fn name(&self) -> &str {
        "Set-Variable"
    }
    fn execute(
        &self,
        args: &[String],
        env: &PsEnv,
        input: &str,
    ) -> Result<String, PowerShellError> {
        let Some(name) = args.first() else {
            return Err(PowerShellError::ParseError(
                "Set-Variable needs a name".into(),
            ));
        };
        let value = if args.len() > 1 {
            args[1..].join(" ")
        } else {
            input.trim_end().to_string()
        };
        env.set_var(name.trim_start_matches('$'), value);
        Ok(String::new())
    }
}

/// `Get-Variable [name]` — list or print variables.
#[derive(Debug)]
pub struct GetVariable;
impl Cmdlet for GetVariable {
    fn name(&self) -> &str {
        "Get-Variable"
    }
    fn execute(
        &self,
        args: &[String],
        env: &PsEnv,
        _input: &str,
    ) -> Result<String, PowerShellError> {
        if let Some(name) = args.first() {
            return Ok(env
                .get_var(name.trim_start_matches('$'))
                .map(|v| v + "\n")
                .unwrap_or_default());
        }
        let mut out = String::new();
        for (k, v) in env.vars() {
            out.push_str(&format!("${k} = {v}\n"));
        }
        Ok(out)
    }
}

/// Compatibility shims for the original minimal cmdlets.
#[derive(Debug)]
pub struct GetCmdlet;
impl Cmdlet for GetCmdlet {
    fn name(&self) -> &str {
        "Get"
    }
    fn execute(
        &self,
        args: &[String],
        _env: &PsEnv,
        _input: &str,
    ) -> Result<String, PowerShellError> {
        if args.is_empty() {
            return Ok("Usage: Get <object>".to_string());
        }
        Ok(format!("Retrieved {}", args.join(" ")))
    }
}

#[derive(Debug)]
pub struct SetCmdlet;
impl Cmdlet for SetCmdlet {
    fn name(&self) -> &str {
        "Set"
    }
    fn execute(
        &self,
        args: &[String],
        _env: &PsEnv,
        _input: &str,
    ) -> Result<String, PowerShellError> {
        if args.len() < 2 {
            return Ok("Usage: Set <property> <value>".to_string());
        }
        Ok(format!("Set {} = {}", args[0], args[1]))
    }
}

// ============================================================================
// INTERPRETER
// ============================================================================

/// Parsed PowerShell command.
#[derive(Debug, Clone, PartialEq)]
pub struct PSCommand {
    pub cmdlet: String,
    pub args: Vec<String>,
    pub pipeline: Vec<PSCommand>,
}

/// PowerShell interpreter.
#[derive(Debug)]
pub struct PowerShell {
    cmdlets: HashMap<String, Box<dyn Cmdlet>>,
    env: PsEnv,
}

impl Default for PowerShell {
    fn default() -> Self {
        Self::new()
    }
}

impl PowerShell {
    pub fn new() -> Self {
        let mut ps = Self {
            cmdlets: HashMap::new(),
            env: PsEnv::new(),
        };
        ps.register_cmdlet(Box::new(GetProcess));
        ps.register_cmdlet(Box::new(GetContent));
        ps.register_cmdlet(Box::new(GetChildItem));
        ps.register_cmdlet(Box::new(GetDate));
        ps.register_cmdlet(Box::new(GetLocation));
        ps.register_cmdlet(Box::new(SetLocation));
        ps.register_cmdlet(Box::new(WriteOutput));
        ps.register_cmdlet(Box::new(SetVariable));
        ps.register_cmdlet(Box::new(GetVariable));
        ps.register_cmdlet(Box::new(GetCmdlet));
        ps.register_cmdlet(Box::new(SetCmdlet));
        ps
    }

    pub fn env(&self) -> &PsEnv {
        &self.env
    }

    pub fn register_cmdlet(&mut self, cmdlet: Box<dyn Cmdlet>) {
        self.cmdlets.insert(cmdlet.name().to_string(), cmdlet);
    }

    pub fn cmdlet_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.cmdlets.keys().cloned().collect();
        v.sort();
        v
    }

    /// Expand `$name` tokens in args using stored variables.
    fn expand_args(&self, args: &[String]) -> Vec<String> {
        args.iter()
            .map(|a| {
                if let Some(name) = a.strip_prefix('$') {
                    self.env.get_var(name).unwrap_or_default()
                } else {
                    a.clone()
                }
            })
            .collect()
    }

    pub fn parse_command(&self, input: &str) -> Result<PSCommand, PowerShellError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(PowerShellError::EmptyCommand);
        }

        // Split by pipe for pipeline
        let parts: Vec<&str> = trimmed.split('|').collect();
        let mut pipeline = Vec::new();

        for part in parts {
            let tokens: Vec<&str> = part.split_whitespace().collect();
            if tokens.is_empty() {
                continue;
            }
            let cmdlet = tokens[0].to_string();
            let args = tokens[1..].iter().map(|s| s.to_string()).collect();
            pipeline.push(PSCommand {
                cmdlet,
                args,
                pipeline: Vec::new(),
            });
        }

        if pipeline.is_empty() {
            return Err(PowerShellError::EmptyCommand);
        }

        let first = pipeline.remove(0);
        Ok(PSCommand { pipeline, ..first })
    }

    /// Run one pipeline stage, threading `input` through.
    fn run_stage(&self, cmd: &PSCommand, input: &str) -> Result<String, PowerShellError> {
        let cmdlet = self
            .cmdlets
            .get(&cmd.cmdlet)
            .ok_or_else(|| PowerShellError::CmdletNotFound(cmd.cmdlet.clone()))?;
        let args = self.expand_args(&cmd.args);
        cmdlet.execute(&args, &self.env, input)
    }

    pub fn execute(&self, cmd: &PSCommand) -> Result<String, PowerShellError> {
        let mut output = self.run_stage(cmd, "")?;

        for next in &cmd.pipeline {
            output = self.run_stage(next, &output)?;
        }

        Ok(output)
    }

    /// Execute one input line. Handles `$name = expr` assignments before
    /// falling through to normal parse+execute.
    pub fn run_line(&self, line: &str) -> Result<String, PowerShellError> {
        let trimmed = line.trim();
        // Variable assignment: $name = <expression>
        if let Some(rest) = trimmed.strip_prefix('$') {
            if let Some((name, rhs)) = rest.split_once('=') {
                let name = name.trim();
                if !name.is_empty() && !name.contains(char::is_whitespace) {
                    // RHS is a command if it resolves to a cmdlet, else a literal string.
                    let value = match self.run_line(rhs.trim()) {
                        Ok(v) => v,
                        Err(PowerShellError::CmdletNotFound(_)) => rhs.trim().to_string(),
                        Err(e) => return Err(e),
                    };
                    self.env.set_var(name, value.trim_end().to_string());
                    return Ok(String::new());
                }
            }
        }
        let cmd = self.parse_command(trimmed)?;
        self.execute(&cmd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_get_aaa() {
        // Arrange
        let ps = PowerShell::new();

        // Act
        let cmd = ps.parse_command("Get-Process");

        // Assert
        assert!(cmd.is_ok());
        assert_eq!(cmd.unwrap().cmdlet, "Get-Process");
    }

    #[test]
    fn test_execute_get_aaa() {
        // Arrange
        let ps = PowerShell::new();

        // Act
        let output = ps.run_line("Get-Process");

        // Assert
        assert!(output.is_ok());
        let out = output.unwrap();
        assert!(out.contains("PID"));
        assert!(out.contains("cargo") || out.contains("PID"));
    }

    #[test]
    fn test_pipeline_threads_output() {
        // Arrange
        let ps = PowerShell::new();

        // Act: Get-Content feeds its output into Write-Output (no args -> echoes input)
        let dir = std::env::temp_dir();
        let f = dir.join(format!("ps-test-{}.txt", std::process::id()));
        std::fs::write(&f, "hello pipeline\n").unwrap();
        let line = format!("Get-Content {} | Write-Output", f.display());
        let out = ps.run_line(&line).unwrap();
        let _ = std::fs::remove_file(&f);

        // Assert
        assert!(out.contains("hello pipeline"));
    }

    #[test]
    fn test_variable_assignment_and_expansion() {
        // Arrange
        let ps = PowerShell::new();

        // Act
        ps.run_line("$msg = hello world").unwrap();
        let out = ps.run_line("Write-Output $msg").unwrap();

        // Assert
        assert_eq!(out.trim(), "hello world");
    }

    #[test]
    fn test_set_location() {
        // Arrange
        let ps = PowerShell::new();
        let start = ps.env().cwd();

        // Act
        ps.run_line("Set-Location /").unwrap();
        assert_eq!(ps.env().cwd(), PathBuf::from("/"));
        ps.run_line(&format!("Set-Location {}", start.display()))
            .unwrap();

        // Assert
        assert_eq!(ps.env().cwd(), start);
    }

    #[test]
    fn test_unknown_cmdlet_aaa() {
        // Arrange
        let ps = PowerShell::new();

        // Act
        let res = ps.run_line("Unknown-Cmdlet arg");

        // Assert
        assert!(res.is_err());
    }
}
