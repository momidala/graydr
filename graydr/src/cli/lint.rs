use crate::cli::args::LintArgs;
use crate::lint::{lint_file, LintSeverity};

pub fn run_lint(args: LintArgs) -> anyhow::Result<()> {
    if args.files.is_empty() {
        eprintln!("error: no input files given to `graydr lint` (check your glob/arguments)");
        std::process::exit(2);
    }

    let mut has_error = false;
    let mut has_warning = false;

    for path in &args.files {
        match lint_file(path) {
            Ok(diagnostics) => {
                for d in &diagnostics {
                    eprintln!("{}", d);
                    match d.severity {
                        LintSeverity::Error => has_error = true,
                        LintSeverity::Warning => has_warning = true,
                    }
                }
            }
            Err(e) => {
                eprintln!("error: {}: {}", path.display(), e);
                has_error = true;
            }
        }
    }

    if has_error || (args.strict && has_warning) {
        std::process::exit(1);
    }
    Ok(())
}
