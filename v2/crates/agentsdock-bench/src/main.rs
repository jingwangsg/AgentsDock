use agentsdock_bench::run_all_benchmarks;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let report = run_all_benchmarks().await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
