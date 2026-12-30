#[tokio::main]
async fn main() -> Result<(), oproxy::StartupError> {
    oproxy::run().await
}
