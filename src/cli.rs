//! The command line every program shares: `-s/--style <file>`, `--dump-css`
//! and `-h/--help`, around whatever arguments the program has of its own.

use std::path::PathBuf;
use std::process::exit;

use crate::Program;

pub struct Cli {
    program: Program,
    usage: &'static str,
    args: std::vec::IntoIter<String>,
    style: Option<PathBuf>,
}

impl Cli {
    pub fn new(program: Program, usage: &'static str) -> Cli {
        Cli::from_args(program, usage, std::env::args().skip(1).collect())
    }

    fn from_args(program: Program, usage: &'static str, args: Vec<String>) -> Cli {
        Cli {
            program,
            usage,
            args: args.into_iter(),
            style: None,
        }
    }

    /// The next argument that's the program's own. The shared ones are
    /// handled on the way: `--style` is remembered, `--dump-css` and `--help`
    /// print and exit.
    pub fn arg(&mut self) -> anyhow::Result<Option<String>> {
        while let Some(arg) = self.args.next() {
            match arg.as_str() {
                "-s" | "--style" => self.style = Some(PathBuf::from(self.value(&arg, "a file")?)),
                "--dump-css" => {
                    print!("{}", self.program.default_css());
                    exit(0);
                }
                "-h" | "--help" => {
                    println!("{}", self.usage);
                    exit(0);
                }
                _ => return Ok(Some(arg)),
            }
        }
        Ok(None)
    }

    /// The value after `flag`; `what` says what it should be ("a file").
    pub fn value(&mut self, flag: &str, what: &str) -> anyhow::Result<String> {
        self.args
            .next()
            .ok_or_else(|| self.error(format!("{flag} needs {what}")))
    }

    /// The value after `flag`, parsed.
    pub fn parse<T: std::str::FromStr>(&mut self, flag: &str, what: &str) -> anyhow::Result<T> {
        let value = self.value(flag, what)?;
        value
            .parse()
            .map_err(|_| self.error(format!("{flag} needs {what}, not {value:?}")))
    }

    /// An argument the program doesn't know.
    pub fn unknown(&self, arg: &str) -> anyhow::Error {
        self.error(format!("unknown argument: {arg}"))
    }

    /// An error about the command line, with the usage after it.
    pub fn error(&self, message: impl std::fmt::Display) -> anyhow::Error {
        anyhow::anyhow!("{message}\n\n{}", self.usage)
    }

    /// The user's stylesheet: `--style`, or the program's default.
    pub fn style(&self) -> PathBuf {
        self.style.clone().unwrap_or_else(|| self.program.style_path())
    }
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use crate::Program;

    const P: Program = Program { name: "test", css: "" };

    fn cli(args: &[&str]) -> Cli {
        Cli::from_args(P, "usage", args.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn shared_flags_are_taken_out() {
        let mut c = cli(&["a", "--style", "/x.css", "--signal", "9", "b"]);
        assert_eq!(c.arg().unwrap().as_deref(), Some("a"));
        assert_eq!(c.arg().unwrap().as_deref(), Some("--signal"));
        assert_eq!(c.parse::<u32>("--signal", "a number").unwrap(), 9);
        assert_eq!(c.arg().unwrap().as_deref(), Some("b"));
        assert_eq!(c.arg().unwrap(), None);
        assert_eq!(c.style(), std::path::PathBuf::from("/x.css"));
    }

    #[test]
    fn missing_or_bad_values_fail() {
        assert!(cli(&["--style"]).arg().is_err());
        let mut c = cli(&["--signal", "x"]);
        c.arg().unwrap();
        assert!(c.parse::<u32>("--signal", "a number").is_err());
    }
}
