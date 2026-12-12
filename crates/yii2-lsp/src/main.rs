use std::path::PathBuf;
use std::process::ExitCode;
use yii2_lsp::project::Workspace;
use yii2_lsp::settings::Settings;

const HELP: &str = "yii2-lsp: language server for the Yii 2 framework

USAGE:
    yii2-lsp                    Run the language server over stdio (what editors do)
    yii2-lsp inspect <DIR>      Print the project model found in DIR as JSON
    yii2-lsp inspect <DIR> --file <FILE>
                                Also show which Yii version and apps FILE belongs to
    yii2-lsp --version
    yii2-lsp --help
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("--stdio") => match yii2_lsp::server::run_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("yii2-lsp: {e}");
                ExitCode::FAILURE
            }
        },
        Some("--version" | "-V") => {
            println!("yii2-lsp {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") => {
            print!("{HELP}");
            ExitCode::SUCCESS
        }
        Some("inspect") => inspect(&args[1..]),
        Some(other) => {
            eprintln!("unknown argument: {other}\n\n{HELP}");
            ExitCode::FAILURE
        }
    }
}

fn inspect(args: &[String]) -> ExitCode {
    let Some(dir) = args.first() else {
        eprintln!("inspect needs a directory\n\n{HELP}");
        return ExitCode::FAILURE;
    };
    let dir = match std::fs::canonicalize(dir) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{dir}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let ws = Workspace::build(&[dir], &Settings::default());
    let mut out = serde_json::to_value(&ws).unwrap_or_default();
    if let Some(pos) = args.iter().position(|a| a == "--file") {
        if let Some(file) = args.get(pos + 1) {
            let path = std::fs::canonicalize(file).unwrap_or_else(|_| PathBuf::from(file));
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let ctx = ws.context_for(&path, &text);
            out["file"] = serde_json::json!({
                "path": path,
                "version": ctx.version,
                "reason": ctx.reason,
                "root": ctx.root.map(|r| r.path.clone()),
                "apps": ctx.apps.iter().map(|a| a.name.clone()).collect::<Vec<_>>(),
            });
        }
    }
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    ExitCode::SUCCESS
}
