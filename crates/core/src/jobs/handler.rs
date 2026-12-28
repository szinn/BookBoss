use std::pin::Pin;

use serde::de::DeserializeOwned;

use crate::Error;

/// Implement this trait on your handler struct. `JOB_TYPE` must match the
/// corresponding `Enqueueable::JOB_TYPE` on the payload.
pub trait JobHandler: Send + Sync + 'static {
    const JOB_TYPE: &'static str;
    const DISPLAY_NAME: &'static str;
    type Payload: DeserializeOwned + Send;

    fn handle(&self, payload: Self::Payload) -> impl Future<Output = Result<(), Error>> + Send;

    /// Called once a job has failed for good: its last attempt has failed, and
    /// that is saved. `error` is the text of that attempt's error. Does nothing
    /// by default.
    ///
    /// Can't change the job's result. An error or a panic here is only logged,
    /// and the call is not repeated. If the server stops first, it is not made.
    fn on_failed(&self, _payload: Self::Payload, _error: &str) -> impl Future<Output = Result<(), Error>> + Send {
        std::future::ready(Ok(()))
    }
}

/// Object-safe erased version of `JobHandler` used for dynamic dispatch.
///
/// Handler authors implement [`JobHandler`] — this trait exists for type-erased
/// storage in the job registry. The blanket impl below bridges the two.
pub trait ErasedJobHandler: Send + Sync {
    /// The job type string this handler is registered for.
    fn job_type(&self) -> &str;
    /// Human-readable display name for this handler.
    fn display_name(&self) -> &str;
    fn handle<'a>(&'a self, payload: serde_json::Value) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;
    fn on_failed<'a>(&'a self, payload: serde_json::Value, error: &'a str) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>>;
}

impl<H: JobHandler> ErasedJobHandler for H {
    fn job_type(&self) -> &str {
        H::JOB_TYPE
    }

    fn display_name(&self) -> &str {
        H::DISPLAY_NAME
    }

    fn handle<'a>(&'a self, payload: serde_json::Value) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move { JobHandler::handle(self, decode_payload::<H>(payload)?).await })
    }

    fn on_failed<'a>(&'a self, payload: serde_json::Value, error: &'a str) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move { JobHandler::on_failed(self, decode_payload::<H>(payload)?, error).await })
    }
}

fn decode_payload<H: JobHandler>(payload: serde_json::Value) -> Result<H::Payload, Error> {
    serde_json::from_value(payload).map_err(|e| Error::Infrastructure(format!("job payload deserialize failed: {e}")))
}
