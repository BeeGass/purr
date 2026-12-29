//! Verify small output manifests against the exact stored bytes.

use super::{Server, Size, now};
use purr_core::artifact::{self, Artifact};
use purr_core::ids::{JobId, Run};
use purr_core::machine::Caller;
use purr_core::msg::{ApiError, ErrorCode, Reply};
use purr_net::layer::digest;

impl Server {
    pub(super) fn publish(
        &mut self,
        caller: &Caller,
        run: Run,
        name: String,
        bytes: &[u8],
    ) -> Result<Reply, ApiError> {
        if bytes.len() > artifact::LIMIT || !artifact::valid(&name) {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "expected a short artifact name and at most 1 MiB",
            ));
        }
        let mut receipt = Artifact {
            run,
            name,
            blob: self.store.preview_blob(bytes),
            sha256: digest(bytes),
            bytes: bytes.len() as u32,
            rows: artifact::rows(bytes),
        };
        if !self.core.check_artifact(caller, &receipt)? {
            if !self.core.is_operator(caller) {
                self.take_up(
                    caller.cred.uid,
                    Size {
                        descriptions: 512,
                        files: bytes.len() as u64,
                    },
                )?;
            }
            receipt.blob = self.store.put_blob(bytes);
            self.stored = true;
            self.core.publish_artifact(now(), caller, &receipt)?;
        }
        Ok(Reply::Artifact(Box::new(receipt), None))
    }

    pub(super) fn fetch(&self, caller: &Caller, job: JobId, name: &str) -> Result<Reply, ApiError> {
        let receipt = self.core.artifact(caller, job, name)?;
        let bytes = self
            .store
            .blob(receipt.blob)
            .map_err(|_| ErrorCode::Internal)?;
        if bytes.len() != receipt.bytes as usize
            || digest(&bytes) != receipt.sha256
            || artifact::rows(&bytes) != receipt.rows
        {
            return Err(ApiError::new(
                ErrorCode::Internal,
                "artifact integrity check failed",
            ));
        }
        Ok(Reply::Artifact(Box::new(receipt.clone()), Some(bytes)))
    }
}
