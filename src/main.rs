use std::process::ExitCode;

fn main() -> ExitCode {
    match yadclient::execute() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
