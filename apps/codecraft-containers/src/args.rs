//! Command line: `codecraft-containers [--socket PATH] [--endpoint NAME] [--engine-home DIR]
//! [--theme Dark|Light|"High Contrast"] [--tab containers|images|volumes|networks|events|migrate]`.

use std::path::PathBuf;

pub const USAGE: &str = "usage: codecraft-containers [--socket PATH] [--endpoint NAME] [--engine-home DIR] \
[--theme NAME] [--tab containers|images|volumes|networks|events|migrate]\n\n\
Monitor containers, images, volumes and networks of the CodeCraft engine or any Docker engine.\n\
  --socket PATH       the Docker API socket to show (else the CodeCraft engine, else the first found)\n\
  --endpoint NAME     a Docker context or engine name (orbstack, desktop-linux, codecraft, …)\n\
  --engine-home DIR   the CodeCraft engine's home (default $CODECRAFT_ENGINE_HOME or ~/.codecraft/engine)\n\
  --theme NAME        Dark, Light or High Contrast (default Dark)\n\
  --tab NAME          the tab to open\n";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Args {
    pub socket: Option<PathBuf>,
    pub endpoint: Option<String>,
    pub engine_home: Option<PathBuf>,
    pub theme: Option<String>,
    pub tab: Option<String>,
    pub help: bool,
    pub version: bool,
}

impl Args {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut out = Self::default();
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            let (flag, inline) = match a.split_once('=') {
                Some((f, v)) if f.starts_with("--") => (f.to_string(), Some(v.to_string())),
                _ => (a.clone(), None),
            };
            let mut value = |name: &str| -> Result<String, String> {
                inline.clone().or_else(|| it.next()).filter(|v| !v.is_empty()).ok_or_else(|| format!("{name} needs a value"))
            };
            match flag.as_str() {
                "--socket" => {
                    let v = value("--socket")?;
                    let p = v.strip_prefix("unix://").unwrap_or(&v);
                    out.socket = Some(PathBuf::from(p));
                }
                "--endpoint" | "--context" => out.endpoint = Some(value("--endpoint")?),
                "--engine-home" => out.engine_home = Some(PathBuf::from(value("--engine-home")?)),
                "--theme" => out.theme = Some(value("--theme")?),
                "--tab" => out.tab = Some(value("--tab")?.to_lowercase()),
                "-h" | "--help" => out.help = true,
                "-V" | "--version" => out.version = true,
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Result<Args, String> {
        Args::parse(a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn arguments_parse() {
        let a = p(&["--socket", "unix:///e/docker.sock", "--endpoint=orbstack", "--theme", "High Contrast", "--tab", "Volumes"])
            .unwrap();
        assert_eq!(a.socket, Some(PathBuf::from("/e/docker.sock")));
        assert_eq!(a.endpoint.as_deref(), Some("orbstack"));
        assert_eq!(a.theme.as_deref(), Some("High Contrast"));
        assert_eq!(a.tab.as_deref(), Some("volumes"));
        assert_eq!(p(&["--engine-home", "/h"]).unwrap().engine_home, Some(PathBuf::from("/h")));
        assert!(p(&["--help"]).unwrap().help && p(&["-V"]).unwrap().version);
        assert_eq!(p(&[]).unwrap(), Args::default());
        assert!(p(&["--socket"]).is_err());
        assert!(p(&["--socket="]).is_err());
        assert!(p(&["--bogus"]).is_err());
    }
}
