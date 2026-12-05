#![forbid(unsafe_code)]

use memory_rust_catalog::tui_progress::render_progress;
use serde_json::{Value, json};
use std::{
    env,
    io::{self, Read, Write},
    process::ExitCode,
};

const LIMIT: u64 = 1024;

fn main() -> ExitCode {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [flag] = args.as_slice() else {
        return ExitCode::from(2);
    };
    if flag != "--show-batch" && flag != "--hide-batch" {
        return ExitCode::from(2);
    }
    let mut input = Vec::new();
    if io::stdin()
        .lock()
        .take(LIMIT + 1)
        .read_to_end(&mut input)
        .is_err()
        || input.len() as u64 > LIMIT
    {
        return ExitCode::from(2);
    }
    let Ok(activity) = serde_json::from_slice::<Value>(&input) else {
        return ExitCode::from(2);
    };
    if !activity.is_object() {
        return ExitCode::from(2);
    }
    let view = render_progress(&activity, false, flag == "--show-batch");
    let value = json!({"version": 1, "metrics": view.metrics});
    match writeln!(io::stdout().lock(), "{value}") {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
