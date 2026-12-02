use std::env;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> io::Result<ExitCode> {
    let phase = env::args().nth(1).expect("reference-transaction phase");
    let git_dir = PathBuf::from(env::var_os("GIT_DIR").expect("hook GIT_DIR"));
    let mut input = io::stdin().lock();
    io::copy(&mut input, &mut io::sink())?;
    let mut trace = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(git_dir.join("hook-trace"))?;
    writeln!(trace, "{phase}")?;

    let exit_code = if phase == "prepared" {
        prepared(&git_dir)?
    } else {
        0
    };
    let mut completed = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(git_dir.join("hook-completions"))?;
    writeln!(completed, "{phase} {exit_code}")?;
    Ok(ExitCode::from(exit_code))
}

fn prepared(git_dir: &Path) -> io::Result<u8> {
    let request = fs::read_to_string(git_dir.join("hook-action"))?;
    let mut lines = request.lines();
    let action = lines.next().expect("prepared hook action");
    let exit_code: u8 = lines
        .next()
        .expect("prepared hook exit code")
        .parse()
        .expect("numeric exit code");
    if action == "none" && exit_code == 1 {
        std::process::exit(i32::from(exit_code));
    }
    let lock = git_dir.join("reftable/tables.list.lock");
    let mut results = String::new();
    let mut record = |operation, result: io::Result<()>| {
        let code = match result {
            Ok(()) => "succeeded".to_owned(),
            Err(err) => err
                .raw_os_error()
                .expect("OS error from filesystem")
                .to_string(),
        };
        results.push_str(&format!("{operation} {code}\n"));
    };
    match action {
        "delete-and-rename" => {
            record("delete", fs::remove_file(&lock));
            record(
                "rename",
                fs::rename(&lock, lock.with_file_name("displaced.lock")),
            );
        }
        "replace" => record("replace", fs::rename(git_dir.join("foreign.lock"), lock)),
        "none" => {}
        _ => panic!("unknown prepared hook action {action}"),
    }
    fs::write(git_dir.join("hook-errors"), results)?;
    Ok(exit_code)
}
