//! Dockerfile AST types.

/// Shell form vs JSON exec form for `RUN`, `CMD`, and `ENTRYPOINT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandForm {
    /// Shell form: executed via `["/bin/sh", "-c", command]`.
    Shell(String),
    /// JSON exec form: executed directly with the given argv.
    Exec(Vec<String>),
}

impl CommandForm {
    /// Convert into an `argv` vector suitable for `execve`.
    pub fn to_argv(&self) -> Vec<String> {
        match self {
            CommandForm::Shell(cmd) => vec!["/bin/sh".into(), "-c".into(), cmd.clone()],
            CommandForm::Exec(args) => args.clone(),
        }
    }
}

/// A parsed Dockerfile instruction with its 1-based starting source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpannedInstruction {
    pub line: usize,
    pub instruction: Instruction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instruction {
    From {
        image: String,
        alias: Option<String>,
    },
    Arg {
        name: String,
        default: Option<String>,
    },
    Env(Vec<(String, String)>),
    Workdir(String),
    Copy {
        sources: Vec<String>,
        dest: String,
        chown: Option<String>,
    },
    Run(CommandForm),
    Cmd(CommandForm),
    Entrypoint(CommandForm),
    /// Metadata-only instructions (`EXPOSE`, `LABEL`, `VOLUME`, `STOPSIGNAL`) preserved for completeness.
    Metadata {
        keyword: String,
        raw: String,
    },
}

/// Parsed Dockerfile containing an ordered list of instructions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dockerfile {
    pub instructions: Vec<SpannedInstruction>,
}

impl Dockerfile {
    /// Return the base image declared by the first `FROM` instruction.
    pub fn base_image(&self) -> Option<&str> {
        self.instructions.iter().find_map(|si| match &si.instruction {
            Instruction::From { image, .. } => Some(image.as_str()),
            _ => None,
        })
    }
}
