//! Build state machine converting a parsed `Dockerfile` + base OCI `ImageConfig`
//! into a concrete sequence of executable guest build steps and final `ImageConfig`.

use crate::ast::{Dockerfile, Instruction};
use crate::parser::expand_vars;
use anyhow::{Result, bail};
use boxer_protocol::ImageConfig;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// A concrete step to execute against the live microVM during `boxer build`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildStep {
    /// Ensure a directory exists inside the guest (emitted for `WORKDIR`).
    EnsureWorkdir { line: usize, path: String },
    /// Copy files/directories from host build context into the guest.
    Copy {
        line: usize,
        sources: Vec<String>,
        dest: String,
        workdir: String,
    },
    /// Execute a command inside the guest with the active `env` and `workdir`.
    Run {
        line: usize,
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        workdir: String,
        display: String,
    },
}

/// Resolved build plan produced from a `Dockerfile` and base image config.
#[derive(Debug, Clone)]
pub struct BuildPlan {
    pub base_image: String,
    pub steps: Vec<BuildStep>,
    pub final_config: ImageConfig,
}

/// Resolve the base image string (expanding any pre-`FROM` `ARG` declarations).
pub fn resolve_base_image(
    dockerfile: &Dockerfile,
    cli_build_args: &BTreeMap<String, String>,
) -> Result<String> {
    let mut args = BTreeMap::new();
    for si in &dockerfile.instructions {
        match &si.instruction {
            Instruction::Arg { name, default } => {
                if let Some(v) = cli_build_args.get(name) {
                    args.insert(name.clone(), v.clone());
                } else if let Some(def) = default {
                    args.insert(name.clone(), expand_vars(def, &args));
                }
            }
            Instruction::From { image, .. } => {
                return Ok(expand_vars(image, &args));
            }
            _ => {}
        }
    }
    bail!("Dockerfile does not contain a FROM instruction")
}

fn merge_vars(
    build_args: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut m = build_args.clone();
    for (k, v) in env {
        m.insert(k.clone(), v.clone());
    }
    m
}

/// Compile a `Dockerfile` on top of `base_config` into concrete `BuildStep`s and `final_config`.
pub fn compile_build_plan(
    dockerfile: &Dockerfile,
    base_config: ImageConfig,
    cli_build_args: &BTreeMap<String, String>,
) -> Result<BuildPlan> {
    let mut config = base_config;
    if config.workdir.is_empty() {
        config.workdir = "/".to_string();
    }

    let mut build_args: BTreeMap<String, String> = BTreeMap::new();
    let mut base_image: Option<String> = None;
    let mut steps = Vec::new();
    let mut seen_from = false;

    for si in &dockerfile.instructions {
        match &si.instruction {
            Instruction::Arg { name, default } => {
                let vars = merge_vars(&build_args, &config.env);
                if let Some(v) = cli_build_args.get(name) {
                    build_args.insert(name.clone(), v.clone());
                } else if let Some(def) = default {
                    build_args.insert(name.clone(), expand_vars(def, &vars));
                }
            }
            Instruction::From { image, .. } => {
                if seen_from {
                    bail!(
                        "line {}: multi-stage FROM is not yet supported in a single microVM build",
                        si.line
                    );
                }
                let resolved = expand_vars(image, &build_args);
                base_image = Some(resolved);
                seen_from = true;
            }
            Instruction::Env(pairs) => {
                for (k, v) in pairs {
                    let vars = merge_vars(&build_args, &config.env);
                    let expanded = expand_vars(v, &vars);
                    config.env.insert(k.clone(), expanded);
                }
            }
            Instruction::Workdir(raw_path) => {
                let vars = merge_vars(&build_args, &config.env);
                let expanded = expand_vars(raw_path, &vars);
                let next_wd = resolve_guest_path(&config.workdir, &expanded);
                config.workdir = next_wd.clone();
                steps.push(BuildStep::EnsureWorkdir {
                    line: si.line,
                    path: next_wd,
                });
            }
            Instruction::Copy {
                sources,
                dest,
                chown: _,
            } => {
                let vars = merge_vars(&build_args, &config.env);
                let expanded_sources: Vec<String> =
                    sources.iter().map(|s| expand_vars(s, &vars)).collect();
                let expanded_dest = expand_vars(dest, &vars);
                steps.push(BuildStep::Copy {
                    line: si.line,
                    sources: expanded_sources,
                    dest: expanded_dest,
                    workdir: config.workdir.clone(),
                });
            }
            Instruction::Run(cmd_form) => {
                let argv = cmd_form.to_argv();
                let display = match cmd_form {
                    crate::ast::CommandForm::Shell(s) => s.clone(),
                    crate::ast::CommandForm::Exec(v) => format!("{v:?}"),
                };
                steps.push(BuildStep::Run {
                    line: si.line,
                    argv,
                    env: config.env.clone(),
                    workdir: config.workdir.clone(),
                    display,
                });
            }
            Instruction::Cmd(cmd_form) => {
                config.cmd = Some(cmd_form.to_argv());
            }
            Instruction::Entrypoint(cmd_form) => {
                config.entrypoint = Some(cmd_form.to_argv());
                // Per Dockerfile spec: setting ENTRYPOINT resets any previously inherited CMD.
                config.cmd = None;
            }
            Instruction::Metadata { .. } => {}
        }
    }

    let base_image = base_image.ok_or_else(|| anyhow::anyhow!("Dockerfile missing FROM"))?;

    Ok(BuildPlan {
        base_image,
        steps,
        final_config: config,
    })
}

/// Resolve a relative or absolute guest path against `current_workdir`, normalizing `.` and `..`.
pub fn resolve_guest_path(current_workdir: &str, target: &str) -> String {
    let raw = if target.starts_with('/') {
        PathBuf::from(target)
    } else {
        Path::new(current_workdir).join(target)
    };

    let mut stack: Vec<String> = Vec::new();
    for comp in raw.components() {
        match comp {
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                stack.pop();
            }
            Component::Normal(seg) => {
                stack.push(seg.to_string_lossy().into_owned());
            }
            Component::Prefix(_) => {}
        }
    }

    if stack.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", stack.join("/"))
    }
}
