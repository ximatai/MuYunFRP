#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    if let Err(error) = muyun_frp_runtime::agent(std::env::args_os().skip(1)).await {
        eprintln!("Agent: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
