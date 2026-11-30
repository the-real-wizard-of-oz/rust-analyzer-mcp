//! The command line this server is started with.

use anyhow::{bail, Result};
use std::{ffi::OsString, path::PathBuf};

pub const USAGE: &str = "\
MCP server for rust-analyzer integration.

Usage: rust-analyzer-mcp [OPTIONS] [--] [WORKSPACE]

Arguments:
  [WORKSPACE]  Path to the workspace root [default: current directory]

Options:
  -h, --help     Print help
  -V, --version  Print version
";

/// What a command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Help,
    Version,
    Serve {
        /// The workspace to analyse, if the command line named one.
        workspace: Option<PathBuf>,
    },
}

/// Reads `args`, which are the arguments after the program's own name.
///
/// Takes them as [`OsString`]s so that a workspace path that is not valid UTF-8 is passed
/// through rather than rejected out of hand.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Action> {
    let mut workspace = None;
    let mut options_ended = false;

    for arg in args {
        // A lone "--" ends the options, which is how a workspace path that starts with '-' gets
        // through.
        if !options_ended && arg == "--" {
            options_ended = true;
            continue;
        }

        // Only an option can be required to be UTF-8; a path is whatever the filesystem says.
        let option = (!options_ended)
            .then(|| arg.to_str())
            .flatten()
            .filter(|arg| arg.starts_with('-'));
        if let Some(option) = option {
            match option {
                "-h" | "--help" => return Ok(Action::Help),
                "-V" | "--version" => return Ok(Action::Version),
                _ => bail!("unknown option '{option}'"),
            }
        }

        if workspace.replace(PathBuf::from(&arg)).is_some() {
            bail!("unexpected extra argument '{}'", arg.to_string_lossy());
        }
    }

    Ok(Action::Serve { workspace })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_at_all_serves_the_current_directory() {
        assert_eq!(parse([]).unwrap(), Action::Serve { workspace: None });
    }

    #[test]
    fn help_and_version_win_over_everything_else() {
        for asked in ["-h", "--help"] {
            assert_eq!(parse(args(&[asked, "/ws"])).unwrap(), Action::Help);
        }
        for asked in ["-V", "--version"] {
            assert_eq!(parse(args(&["/ws", asked])).unwrap(), Action::Version);
        }
    }

    #[test]
    fn the_workspace_is_the_argument_that_is_not_an_option() {
        assert_eq!(
            parse(args(&["/ws"])).unwrap(),
            Action::Serve {
                workspace: Some(PathBuf::from("/ws"))
            }
        );
    }

    #[test]
    fn a_workspace_can_be_named_after_the_options_end() {
        for path in ["-weird-name", "--help"] {
            assert_eq!(
                parse(args(&["--", path])).unwrap(),
                Action::Serve {
                    workspace: Some(PathBuf::from(path))
                },
                "{path}"
            );
        }
    }

    #[test]
    fn a_command_line_that_makes_no_sense_says_so() {
        for nonsense in [&["--nope"][..], &["-x"][..], &["/ws", "/other"][..]] {
            assert!(parse(args(nonsense)).is_err(), "{nonsense:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_path_need_not_be_utf8() {
        use std::os::unix::ffi::OsStringExt;

        let odd = OsString::from_vec(vec![b'/', 0xff, b'w']);

        assert_eq!(
            parse([odd.clone()]).unwrap(),
            Action::Serve {
                workspace: Some(PathBuf::from(odd))
            }
        );
    }

    fn args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }
}
