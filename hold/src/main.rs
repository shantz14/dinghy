mod server;
mod kv;
mod wal;
mod snapshot;

use log::LevelFilter;
use tonic::transport::Server;
use clap::Parser;

use crate::{server::{MyKvService, hold::kv_service_server::KvServiceServer}};

const DEFAULT_DATA_PATH: &str = "./data";
const DEFAULT_SNAPSHOT_TRIGGER: u32 = 5;

#[derive(Parser, Debug)]
#[command(version, about, long_about = None)]
struct Args {
    #[arg(short, long, default_value_t = DEFAULT_DATA_PATH.to_owned())]
    data_dir: String,

    // TODO: make this based on wal size in bytes probably
    #[arg(short, long, default_value_t = DEFAULT_SNAPSHOT_TRIGGER)]
    snapshot_trigger: u32
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    env_logger::builder()
        .filter_level(LevelFilter::Warn)
        .init();

    let addr = "[::1]:50051".parse()?;
    let kv_service = MyKvService::new(args);

    println!("Running hold server on 50051...");

    Server::builder()
        .add_service(KvServiceServer::new(kv_service))
        .serve(addr)
        .await?;

    Ok(())
}

