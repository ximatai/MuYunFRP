#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    muyun_frp_runtime::server_command(std::env::args_os().skip(1))
        .await
        .into()
}
