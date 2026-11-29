//! MCP server の bin が受け付けるコマンドライン引数。
//!
//! 引数が無ければ stdio の MCP server として動く。`--version` は `<bin> <version>` を出して
//! exit 0、`--help`（`-h`）は usage を stdout に出して exit 0、それ以外の引数は usage を stderr に
//! 出して exit 2（いずれも server は起動しない）。
//! 設定は引数ではなく環境変数で渡す（README）。

use std::ffi::OsString;
use std::io::Write;

/// 引数を解釈した結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliAction {
    /// 引数なし: MCP server として動く
    Serve,
    /// `--version` だけ
    Version,
    /// `--help` か `-h` だけ
    Help,
    /// それ以外
    Usage,
}

/// `argv[0]` を除いた引数を解釈する
pub fn parse_args<I: IntoIterator<Item = OsString>>(args: I) -> CliAction {
    let mut args = args.into_iter();
    match (args.next(), args.next()) {
        (None, _) => CliAction::Serve,
        (Some(a), None) if a == "--version" => CliAction::Version,
        (Some(a), None) if a == "--help" || a == "-h" => CliAction::Help,
        _ => CliAction::Usage,
    }
}

/// `--version` の出力（改行なし）
pub fn version_line(bin: &str) -> String {
    format!("{bin} {}", env!("CARGO_PKG_VERSION"))
}

/// usage の文面
pub fn usage(bin: &str) -> String {
    format!(
        "Usage: {bin} [--version | --help]\n\n\
         Runs the MCP server over stdio when started without arguments.\n\
         Configuration is read from environment variables (see README).\n"
    )
}

/// bin の `main` の最初に呼ぶ。`Serve` なら何もせずに戻り、それ以外は出力して process を終える
pub fn handle_args(bin: &str) {
    match parse_args(std::env::args_os().skip(1)) {
        CliAction::Serve => {}
        CliAction::Version => {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{}", version_line(bin));
            let _ = out.flush();
            std::process::exit(0);
        }
        CliAction::Help => {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(usage(bin).as_bytes());
            let _ = out.flush();
            std::process::exit(0);
        }
        CliAction::Usage => {
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(usage(bin).as_bytes());
            let _ = err.flush();
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> CliAction {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn no_arguments_serve() {
        assert_eq!(parse(&[]), CliAction::Serve);
    }

    #[test]
    fn version_flag_alone_prints_version() {
        assert_eq!(parse(&["--version"]), CliAction::Version);
        assert_eq!(
            version_line("research-server"),
            format!("research-server {}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn help_flag_alone_prints_help() {
        assert_eq!(parse(&["--help"]), CliAction::Help);
        assert_eq!(parse(&["-h"]), CliAction::Help);
    }

    #[test]
    fn anything_else_is_usage() {
        for args in [
            &["-V"][..],
            &["--help", "x"],
            &["-h", "--version"],
            &["--HELP"],
            &["version"],
            &["--version", "x"],
            &["x", "--version"],
            &[""],
            &["--VERSION"],
        ] {
            assert_eq!(parse(args), CliAction::Usage, "{args:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_argument_is_usage() {
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(
            parse_args([OsString::from_vec(vec![0xff])]),
            CliAction::Usage
        );
    }

    #[test]
    fn usage_names_the_bin() {
        let u = usage("review-server");
        assert!(
            u.starts_with("Usage: review-server [--version | --help]\n"),
            "{u}"
        );
    }
}
