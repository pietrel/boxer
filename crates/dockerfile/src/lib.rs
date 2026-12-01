//! Dockerfile parser and build state machine for Boxer.

pub mod ast;
pub mod parser;
pub mod state;

pub use ast::{CommandForm, Dockerfile, Instruction, SpannedInstruction};
pub use parser::{ParseError, expand_vars, parse_dockerfile};
pub use state::{BuildPlan, BuildStep, compile_build_plan, resolve_base_image, resolve_guest_path};

#[cfg(test)]
mod tests {
    use super::*;
    use boxer_protocol::ImageConfig;
    use std::collections::BTreeMap;

    #[test]
    fn parses_complex_dockerfile_and_compiles_plan() {
        let df_src = r#"
# Base image with build arg
ARG ALPINE_VER=3.20
FROM alpine:${ALPINE_VER}

ENV APP_HOME=/opt/app \
    GREETING="hello world"
ENV LEGACY_KEY legacy value here

WORKDIR $APP_HOME
WORKDIR sub/dir

COPY --chown=0:0 ./app.sh ./config.toml ./
RUN echo "$GREETING" && \
    # comment inside continuation
    ls -la

ENTRYPOINT ["/bin/sh", "-c"]
CMD ["echo done"]
"#;
        let df = parse_dockerfile(df_src).expect("failed to parse Dockerfile");
        let mut cli_args = BTreeMap::new();
        cli_args.insert("ALPINE_VER".into(), "3.21".into());

        assert_eq!(resolve_base_image(&df, &cli_args).unwrap(), "alpine:3.21");

        let mut base_cfg = ImageConfig::new();
        base_cfg.env.insert("PATH".into(), "/usr/bin:/bin".into());
        base_cfg.cmd = Some(vec!["/bin/sh".into()]);

        let plan = compile_build_plan(&df, base_cfg, &cli_args).unwrap();
        assert_eq!(plan.base_image, "alpine:3.21");
        assert_eq!(plan.final_config.workdir, "/opt/app/sub/dir");
        assert_eq!(
            plan.final_config.env.get("GREETING").map(String::as_str),
            Some("hello world")
        );
        assert_eq!(
            plan.final_config.env.get("LEGACY_KEY").map(String::as_str),
            Some("legacy value here")
        );
        assert_eq!(
            plan.final_config.entrypoint,
            Some(vec!["/bin/sh".into(), "-c".into()])
        );
        assert_eq!(plan.final_config.cmd, Some(vec!["echo done".into()]));

        // Expected build steps: EnsureWorkdir(/opt/app), EnsureWorkdir(/opt/app/sub/dir), Copy, Run
        assert_eq!(plan.steps.len(), 4);
        assert!(matches!(&plan.steps[0], BuildStep::EnsureWorkdir { path, .. } if path == "/opt/app"));
        assert!(matches!(&plan.steps[1], BuildStep::EnsureWorkdir { path, .. } if path == "/opt/app/sub/dir"));
        assert!(matches!(&plan.steps[2], BuildStep::Copy { sources, dest, .. } if sources.len() == 2 && dest == "./"));
        assert!(matches!(&plan.steps[3], BuildStep::Run { workdir, .. } if workdir == "/opt/app/sub/dir"));
    }

    #[test]
    fn entrypoint_resets_inherited_cmd() {
        let df = parse_dockerfile("FROM alpine\nENTRYPOINT [\"/app\"]\n").unwrap();
        let mut base = ImageConfig::new();
        base.cmd = Some(vec!["/bin/sh".into()]);
        let plan = compile_build_plan(&df, base, &BTreeMap::new()).unwrap();
        assert_eq!(plan.final_config.entrypoint, Some(vec!["/app".into()]));
        assert_eq!(plan.final_config.cmd, None);
    }

    #[test]
    fn expands_default_and_alt_vars() {
        let mut vars = BTreeMap::new();
        vars.insert("FOO".into(), "bar".into());
        assert_eq!(expand_vars("${FOO:-def}-${MISSING:-fallback}", &vars), "bar-fallback");
        assert_eq!(expand_vars("${FOO:+present}-${MISSING:+nope}", &vars), "present-");
        assert_eq!(expand_vars("\\$FOO $FOO", &vars), "$FOO bar");
    }
}
