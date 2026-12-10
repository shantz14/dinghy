use tonic::{Request, Response, Status};
use log::{info};

use std::sync::Mutex;
use std::path::Path;

use hold::kv_service_server::{KvService};
use hold::{GetReply, GetRequest};

use crate::Args;
use crate::kv::{Store};
use crate::server::hold::{DeleteReply, DeleteRequest, ListReply, ListRequest, PutReply, PutRequest};

pub mod hold {
    tonic::include_proto!("hold"); // The string specified here must match the proto package name
}

#[derive(Debug)]
pub struct MyKvService {
    pub store: Mutex<Store>,
}

impl MyKvService {
    pub fn new(args: Args) -> Self {
        let path = Path::new(&args.data_dir);
        Self { store: Mutex::new(Store::new(path).expect("Failed to create Store")) }
    }
}

#[tonic::async_trait]
impl KvService for MyKvService {
    async fn get(
        &self,
        request: Request<GetRequest>,
    ) -> Result<Response<GetReply>, Status> {
        info!("Got a request: {:?}", request);

        let store = self.store.lock().unwrap();
        let kv = store.get(request.into_inner().key)
            .map_err(|e| Status::internal(format!("Internal Store error: {e}")))?;

        let reply = GetReply {
            kv,
            revision: store.revision,
        };

        Ok(Response::new(reply))
    }
    async fn put(
        &self,
        request: Request<PutRequest>,
    ) -> Result<Response<PutReply>, Status> {
        info!("Got a request: {:?}", request);

        let put_req = request.into_inner();
        let mut store = self.store.lock().unwrap();
        let revision = store.put(put_req.key, put_req.value)
            .map_err(|e| Status::internal(format!("Internal Store error: {e}")))?;

        let reply = PutReply{
            revision,
        };

        Ok(Response::new(reply))
    }
    async fn delete(
        &self,
        request: Request<DeleteRequest>,
    ) -> Result<Response<DeleteReply>, Status> {
        info!("Got a request: {:?}", request);

        let (revision, deleted) = self.store.lock().unwrap().delete(request.into_inner().key)
            .map_err(|e| Status::internal(format!("Internal Store error: {e}")))?;

        let reply = DeleteReply{
            revision,
            deleted,
        };

        Ok(Response::new(reply))
    }
    async fn list(
        &self,
        request: Request<ListRequest>,
    ) -> Result<Response<ListReply>, Status> {
        info!("Got a request: {:?}", request);

        let store = self.store.lock().unwrap();
        let (revision, list) = store.range(request.into_inner().prefix)
            .map_err(|e| Status::internal(format!("Internal Store error: {e}")))?;
        let reply = ListReply {
            list,
            revision,
        };

        Ok(Response::new(reply))
    }
}

#[cfg(test)] mod tests {
    use clap::Parser;
    use tempfile::TempDir;

    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_concurrent_puts() {
        let data_dir = TempDir::new().unwrap();
        let args = Args::try_parse_from(["hold", "--data-dir", data_dir.path().to_str().unwrap()]).unwrap();

        let s = std::sync::Arc::new(MyKvService::new(args));

        let mut tasks = Vec::new();

        let task_count: u32 = 10;
        for i in 0..task_count {
            let s = s.clone();
            let req = Request::new(PutRequest {
                key: (i*32).to_le_bytes().to_vec(),
                value: (i*72).to_le_bytes().to_vec(),
            });
            tasks.push(tokio::spawn(async move {
                s.put(req).await.unwrap();
            }));
        }

        for task in tasks {
            task.await.unwrap();
        }

        assert_eq!(s.store.lock().unwrap().map.len(), task_count.try_into().unwrap());
    }

    // TODO Restart from WAL
    //      Restart from WAL and snapshot
}

