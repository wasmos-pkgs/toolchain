//! CLI wrapper for `wasmos-postlink`, invoked automatically by `clang` after `wasm-ld`.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use wasmos_postlink::{
    dyncall_report, rewrite_module_with_options, PostlinkError, PostlinkOptions,
};

const USAGE: &str = "usage: wasmos-postlink [options] <input.wasm> [-o <output.wasm>]

  -o <file>               write the result to <file> (default: over the input)
  -L <dir>                search <dir> for the shared libraries the module names
  --dyncall-may-fork      let fork work under RV64 dynamic code: every call through a
                          function pointer becomes a fork call site
  --dyncall-report[=<file>]
                          also report what --dyncall-may-fork would cost this module, on
                          standard error or appended to <file>; the result is not affected
  -v, --verbose           say what was done

The environment variable WASMOS_POSTLINK_REPORT=<file> is --dyncall-report=<file> for every
run, which collects reports from a whole build.";

/// Where a report goes.
enum ReportTo {
    Stderr,
    File(String),
}

/// The report of `--dyncall-report`: the module's class and what `--dyncall-may-fork` costs.
fn report_text(path: &str, wasm: &[u8], lib_dirs: &[PathBuf]) -> Result<String, String> {
    let report = match dyncall_report(wasm, lib_dirs) {
        Ok(report) => report,
        Err(PostlinkError::AlreadyInstrumented) => {
            return Ok(format!(
                "wasmos-postlink: {path}: already instrumented, nothing to report\n"
            ));
        }
        Err(e) => return Err(format!("{path}: {e}")),
    };
    let mut out = String::new();
    let _ = writeln!(out, "wasmos-postlink: {path}: fork class: {}", report.class);
    let _ = writeln!(
        out,
        "wasmos-postlink: {path}: {} defined functions; {} gates for {} indirect calls",
        report.defined_functions, report.gates, report.gated_calls
    );
    let _ = writeln!(
        out,
        "wasmos-postlink: {path}: instrumented functions: {} without --dyncall-may-fork, {} with",
        report.without_flag.instrumented_functions, report.with_flag.instrumented_functions
    );
    let _ = writeln!(
        out,
        "wasmos-postlink: {path}: code bytes: {} from the linker, {} without --dyncall-may-fork, \
         {} with",
        report.linked_code_bytes, report.without_flag.code_bytes, report.with_flag.code_bytes
    );
    Ok(out)
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let mut input: Option<String> = None;
    let mut output: Option<String> = None;
    let mut lib_dirs: Vec<PathBuf> = Vec::new();
    let mut verbose = false;
    let mut options = PostlinkOptions::default();
    let mut report_to = env::var("WASMOS_POSTLINK_REPORT")
        .ok()
        .filter(|path| !path.is_empty())
        .map(ReportTo::File);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-o" => {
                output = Some(
                    args.next()
                        .ok_or_else(|| "missing path after -o".to_string())?,
                );
            }
            "-L" => {
                let dir = args
                    .next()
                    .ok_or_else(|| "missing path after -L".to_string())?;
                lib_dirs.push(PathBuf::from(dir));
            }
            s if s.starts_with("-L") && s.len() > 2 => {
                lib_dirs.push(PathBuf::from(s.get(2..).unwrap_or_default()));
            }
            "-v" | "--verbose" => verbose = true,
            "--dyncall-may-fork" => options.dyncall_may_fork = true,
            "--dyncall-report" => report_to = Some(ReportTo::Stderr),
            s if s.starts_with("--dyncall-report=") => {
                let path = s.get("--dyncall-report=".len()..).unwrap_or_default();
                if path.is_empty() {
                    return Err("missing path after --dyncall-report=".to_string());
                }
                report_to = Some(ReportTo::File(path.to_string()));
            }
            "-h" | "--help" => {
                let _ = writeln!(io::stdout(), "{USAGE}");
                return Ok(());
            }
            other if !other.starts_with('-') && input.is_none() => {
                input = Some(other.to_string());
            }
            other => return Err(format!("unknown argument: {other}\n{USAGE}")),
        }
    }

    let in_path = input.ok_or_else(|| USAGE.to_string())?;
    let out_path = output.unwrap_or_else(|| in_path.clone());

    let bytes = fs::read(&in_path).map_err(|e| format!("failed to read {in_path}: {e}"))?;
    let (rewritten, stats) = rewrite_module_with_options(&bytes, &lib_dirs, options)
        .map_err(|e| format!("{in_path}: {e}"))?;

    if verbose {
        let _ = writeln!(
            io::stderr(),
            "wasmos-postlink: {}: {}/{} defined functions fork-reachable (instrumented={}); \
             {} gates for {} indirect calls",
            in_path,
            stats.fork_reachable_functions,
            stats.defined_functions,
            stats.instrumented,
            stats.gates,
            stats.gated_calls
        );
        if stats.signal_poll_import_added {
            let _ = writeln!(
                io::stderr(),
                "wasmos-postlink: {in_path}: added import env.__submilli_signal_poll"
            );
        }
        if let Some(class) = stats.fork_class {
            let _ = writeln!(
                io::stderr(),
                "wasmos-postlink: {in_path}: fork class: {class}"
            );
        }
    }

    // The report names the output, which is what a build knows the module by.
    match report_to {
        None => {}
        Some(ReportTo::Stderr) => {
            let text = report_text(&out_path, &bytes, &lib_dirs)?;
            let _ = io::stderr().write_all(text.as_bytes());
        }
        Some(ReportTo::File(report_path)) => {
            let text = report_text(&out_path, &bytes, &lib_dirs)?;
            // One write per report, so that reports from parallel links do not interleave.
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&report_path)
                .and_then(|mut file| file.write_all(text.as_bytes()))
                .map_err(|e| format!("failed to write {report_path}: {e}"))?;
        }
    }

    fs::write(&out_path, rewritten).map_err(|e| format!("failed to write {out_path}: {e}"))?;
    Ok(())
}

fn main() -> ExitCode {
    if let Err(err) = run() {
        let _ = writeln!(io::stderr(), "wasmos-postlink: error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
