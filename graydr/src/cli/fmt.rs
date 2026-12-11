use crate::cli::args::FmtArgs;

/// Exit code conventions for `graydr fmt --check`, so CI can tell "needs reformatting"
/// (a normal, expected finding) apart from "a file could not even be parsed" (a real
/// error). `graydr fmt` without `--check` also uses `EXIT_ERROR` for parse/IO failures.
const EXIT_UNFORMATTED: i32 = 1;
const EXIT_ERROR: i32 = 2;

pub fn run_fmt(args: FmtArgs) -> anyhow::Result<()> {
    if args.files.is_empty() {
        eprintln!("error: no input files given to `graydr fmt` (check your glob/arguments)");
        std::process::exit(EXIT_ERROR);
    }

    let mut any_changed = false;
    let mut any_error = false;

    // Process every file even if an earlier one fails to parse/format, so a single bad
    // file in a large `fmt --check` run doesn't hide the status of every other file —
    // CI should see a complete summary, not just the first failure.
    for path in &args.files {
        match crate::fmt::format_file(path, args.check) {
            Ok(changed) => {
                if changed {
                    any_changed = true;
                    if args.check {
                        eprintln!("would reformat: {}", path.display());
                    } else {
                        eprintln!("formatted: {}", path.display());
                    }
                }
            }
            Err(e) => {
                any_error = true;
                eprintln!("error: {}: {}", path.display(), e);
            }
        }
    }

    // A hard error (unreadable/unparseable file) always wins over "just needs
    // reformatting" — it's the more actionable, more severe condition.
    if any_error {
        std::process::exit(EXIT_ERROR);
    }
    if args.check && any_changed {
        std::process::exit(EXIT_UNFORMATTED);
    }
    Ok(())
}
