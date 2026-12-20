use anyhow::{Result, anyhow};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;

pub type Task = Map<String, Value>;

#[derive(Clone, Debug)]
pub struct NamedProc {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub body: Task,
    pub atom: bool,
    pub line: i64,
}

#[derive(Clone, Debug)]
pub struct FunctionDef {
    pub params: Vec<FunctionParam>,
    pub body: Task,
    pub atom: bool,
    pub line: i64,
}

#[derive(Clone, Debug)]
pub struct FunctionParam {
    pub name: String,
    pub default: Option<Value>,
}

#[derive(Clone, Debug)]
pub struct Program {
    pub default_state: Map<String, Value>,
    pub order: Vec<Task>,
    pub named_procs: HashMap<String, NamedProc>,
    pub functions: HashMap<String, FunctionDef>,
    pub save_states: Map<String, Value>,
    pub completion_args: Map<String, Value>,
}

#[derive(Clone, Debug)]
pub struct ProgramLoadContext {
    pub program_path: PathBuf,
    pub program_dir: PathBuf,
    pub inserts_dir: Option<PathBuf>,
}

impl ProgramLoadContext {
    pub fn new(program_path: PathBuf, inserts_dir: Option<PathBuf>) -> Result<Self> {
        // `Path::new("test.ie").parent()` is `Some("")` (an empty path), not `None`, when the
        // program is given as a bare filename. An empty dir later becomes the child process's
        // `current_dir`, and `chdir("")` fails with ENOENT — so normalize it to ".".
        let parent = program_path
            .parent()
            .ok_or_else(|| anyhow!("Program path has no parent directory"))?;
        let program_dir = if parent.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            parent.to_path_buf()
        };
        if let Some(dir) = inserts_dir.as_ref() {
            if !dir.is_dir() {
                return Err(anyhow!(
                    "--inserts-dir must be an existing directory, got '{}'",
                    dir.display()
                ));
            }
        };
        Ok(Self {
            program_path,
            program_dir,
            inserts_dir,
        })
    }
}
