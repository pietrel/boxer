//! Dockerfile parser with line continuations, comments, exec/shell forms,
//! `ENV`/`ARG` parsing, and `$VAR` / `${VAR:-default}` interpolation.

use crate::ast::{CommandForm, Dockerfile, Instruction, SpannedInstruction};
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("line {line}: {message}")]
    Syntax { line: usize, message: String },
}

/// Parse Dockerfile text into a structured `Dockerfile` AST.
pub fn parse_dockerfile(input: &str) -> Result<Dockerfile, ParseError> {
    let logical_lines = join_logical_lines(input);
    let mut instructions = Vec::new();

    for (line_no, raw_line) in logical_lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let (keyword_raw, rest) = split_first_token(trimmed);
        let keyword = keyword_raw.to_ascii_uppercase();
        let rest = rest.trim();

        let instruction = match keyword.as_str() {
            "FROM" => parse_from(line_no, rest)?,
            "ARG" => parse_arg(line_no, rest)?,
            "ENV" => parse_env(line_no, rest)?,
            "WORKDIR" => {
                if rest.is_empty() {
                    return Err(ParseError::Syntax {
                        line: line_no,
                        message: "WORKDIR requires a path argument".into(),
                    });
                }
                Instruction::Workdir(rest.to_string())
            }
            "COPY" => parse_copy(line_no, rest)?,
            "RUN" => Instruction::Run(parse_command_form(line_no, "RUN", rest)?),
            "CMD" => Instruction::Cmd(parse_command_form(line_no, "CMD", rest)?),
            "ENTRYPOINT" => Instruction::Entrypoint(parse_command_form(line_no, "ENTRYPOINT", rest)?),
            "LABEL" | "EXPOSE" | "VOLUME" | "STOPSIGNAL" | "MAINTAINER" | "SHELL" => {
                Instruction::Metadata {
                    keyword,
                    raw: rest.to_string(),
                }
            }
            other => {
                return Err(ParseError::Syntax {
                    line: line_no,
                    message: format!("unsupported Dockerfile instruction '{other}'"),
                });
            }
        };

        instructions.push(SpannedInstruction {
            line: line_no,
            instruction,
        });
    }

    Ok(Dockerfile { instructions })
}

/// Join backslash-continued lines while skipping comments between continuation lines.
fn join_logical_lines(input: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut start_line = 0usize;
    let mut continuing = false;

    for (idx, raw) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw.trim_end_matches('\r');

        if !continuing {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            start_line = line_no;
            current.clear();
        } else if line.trim_start().starts_with('#') {
            // Docker ignores comment lines inside a line continuation.
            continue;
        }

        let trimmed_end = line.trim_end_matches([' ', '\t']);
        if let Some(without_slash) = trimmed_end.strip_suffix('\\') {
            current.push_str(without_slash);
            continuing = true;
        } else {
            current.push_str(line);
            out.push((start_line, std::mem::take(&mut current)));
            continuing = false;
        }
    }

    if continuing && !current.trim().is_empty() {
        out.push((start_line, current));
    }

    out
}

fn split_first_token(s: &str) -> (&str, &str) {
    match s.find(|c: char| c.is_whitespace()) {
        Some(pos) => (&s[..pos], &s[pos..]),
        None => (s, ""),
    }
}

fn parse_from(line: usize, rest: &str) -> Result<Instruction, ParseError> {
    let mut tokens: Vec<&str> = rest.split_whitespace().collect();
    // Drop optional --platform=... flag if present.
    tokens.retain(|t| !t.starts_with("--platform="));

    if tokens.is_empty() {
        return Err(ParseError::Syntax {
            line,
            message: "FROM requires an image reference".into(),
        });
    }

    let image = tokens[0].to_string();
    let alias = if tokens.len() >= 3 && tokens[1].eq_ignore_ascii_case("AS") {
        Some(tokens[2].to_string())
    } else if tokens.len() == 1 {
        None
    } else {
        return Err(ParseError::Syntax {
            line,
            message: format!("invalid FROM syntax: '{rest}'"),
        });
    };

    Ok(Instruction::From { image, alias })
}

fn parse_arg(line: usize, rest: &str) -> Result<Instruction, ParseError> {
    if rest.is_empty() {
        return Err(ParseError::Syntax {
            line,
            message: "ARG requires a variable name".into(),
        });
    }
    if let Some((name, val)) = rest.split_once('=') {
        Ok(Instruction::Arg {
            name: name.trim().to_string(),
            default: Some(unquote(val.trim())),
        })
    } else {
        Ok(Instruction::Arg {
            name: rest.trim().to_string(),
            default: None,
        })
    }
}

fn parse_env(line: usize, rest: &str) -> Result<Instruction, ParseError> {
    if rest.is_empty() {
        return Err(ParseError::Syntax {
            line,
            message: "ENV requires key/value arguments".into(),
        });
    }

    // Check whether this uses modern `KEY=VAL ...` form or legacy `KEY VALUE` form.
    let first_tok = split_first_token(rest).0;
    if !first_tok.contains('=') {
        // Legacy form: `ENV KEY value with spaces`
        let (key, val) = split_first_token(rest);
        let val = val.trim();
        return Ok(Instruction::Env(vec![(key.to_string(), unquote(val))]));
    }

    // Modern form: one or more `KEY=VALUE` pairs with shell-like quoting.
    let pairs = parse_key_value_pairs(line, rest)?;
    if pairs.is_empty() {
        return Err(ParseError::Syntax {
            line,
            message: "ENV parsed zero key/value pairs".into(),
        });
    }
    Ok(Instruction::Env(pairs))
}

fn parse_key_value_pairs(line: usize, input: &str) -> Result<Vec<(String, String)>, ParseError> {
    let mut pairs = Vec::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }

        // Read key up to '='
        let key_start = i;
        while i < chars.len() && chars[i] != '=' && !chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] != '=' {
            return Err(ParseError::Syntax {
                line,
                message: format!("expected '=' in ENV near '{}'", &input[key_start..]),
            });
        }
        let key: String = chars[key_start..i].iter().collect();
        i += 1; // skip '='

        // Read value (quoted or unquoted)
        let mut val = String::new();
        if i < chars.len() && (chars[i] == '"' || chars[i] == '\'') {
            let quote = chars[i];
            i += 1;
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '\\' && quote == '"' && i + 1 < chars.len() {
                    i += 1;
                    val.push(chars[i]);
                    i += 1;
                } else if chars[i] == quote {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    val.push(chars[i]);
                    i += 1;
                }
            }
            if !closed {
                return Err(ParseError::Syntax {
                    line,
                    message: format!("unterminated quote in ENV value for '{key}'"),
                });
            }
        } else {
            while i < chars.len() && !chars[i].is_whitespace() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 1;
                    val.push(chars[i]);
                    i += 1;
                } else {
                    val.push(chars[i]);
                    i += 1;
                }
            }
        }

        pairs.push((key, val));
    }

    Ok(pairs)
}

fn parse_copy(line: usize, rest: &str) -> Result<Instruction, ParseError> {
    let mut chown = None;
    let mut remaining = rest.trim();

    // Parse leading `--flag=value` options
    while remaining.starts_with("--") {
        let (flag, after) = split_first_token(remaining);
        if let Some(val) = flag.strip_prefix("--chown=") {
            chown = Some(val.to_string());
        } else if flag.starts_with("--chmod=") {
            // Accepted for compatibility.
        } else {
            return Err(ParseError::Syntax {
                line,
                message: format!("unsupported COPY flag '{flag}'"),
            });
        }
        remaining = after.trim();
    }

    let args: Vec<String> = if remaining.starts_with('[') {
        serde_json::from_str(remaining).map_err(|e| ParseError::Syntax {
            line,
            message: format!("invalid JSON array in COPY: {e}"),
        })?
    } else {
        shell_split(remaining)
    };

    if args.len() < 2 {
        return Err(ParseError::Syntax {
            line,
            message: "COPY requires at least one source and a destination".into(),
        });
    }

    let dest = args.last().unwrap().clone();
    let sources = args[..args.len() - 1].to_vec();

    Ok(Instruction::Copy {
        sources,
        dest,
        chown,
    })
}

fn parse_command_form(line: usize, name: &str, rest: &str) -> Result<CommandForm, ParseError> {
    if rest.is_empty() {
        return Err(ParseError::Syntax {
            line,
            message: format!("{name} requires an argument"),
        });
    }
    if rest.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(rest) {
            return Ok(CommandForm::Exec(arr));
        }
    }
    Ok(CommandForm::Shell(rest.to_string()))
}

fn unquote(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn shell_split(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => {
                quote = None;
            }
            Some('"') if c == '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            Some(_) => cur.push(c),
            None => match c {
                '"' | '\'' => quote = Some(c),
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(c),
            },
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Expand `$VAR`, `${VAR}`, `${VAR:-default}`, and `${VAR:+alt}` using `vars`.
pub fn expand_vars(input: &str, vars: &BTreeMap<String, String>) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '$' {
            out.push('$');
            i += 2;
            continue;
        }

        if chars[i] != '$' {
            out.push(chars[i]);
            i += 1;
            continue;
        }

        if i + 1 >= chars.len() {
            out.push('$');
            break;
        }

        if chars[i + 1] == '{' {
            if let Some(close) = chars[i + 2..].iter().position(|&c| c == '}') {
                let expr: String = chars[i + 2..i + 2 + close].iter().collect();
                if let Some((name, default)) = expr.split_once(":-") {
                    match vars.get(name) {
                        Some(v) if !v.is_empty() => out.push_str(v),
                        _ => out.push_str(default),
                    }
                } else if let Some((name, alt)) = expr.split_once(":+") {
                    if vars.get(name).is_some_and(|v| !v.is_empty()) {
                        out.push_str(alt);
                    }
                } else if let Some(val) = vars.get(&expr) {
                    out.push_str(val);
                }
                i = i + 2 + close + 1;
                continue;
            }
        }

        // Plain $NAME
        let start = i + 1;
        let mut end = start;
        while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
            end += 1;
        }
        if end > start {
            let name: String = chars[start..end].iter().collect();
            if let Some(val) = vars.get(&name) {
                out.push_str(val);
            }
            i = end;
        } else {
            out.push('$');
            i += 1;
        }
    }

    out
}
