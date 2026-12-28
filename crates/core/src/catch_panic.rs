use std::{any::Any, panic::AssertUnwindSafe};

use futures::FutureExt;

use crate::Error;

/// Runs a job's future, and turns a panic in it into an error.
///
/// Only a panic in a poll of `future` is caught, so a function that can panic
/// before it returns its future must be called inside the future given here.
///
/// Going on after a panic is safe enough here: unwinding drops an open
/// transaction, which rolls it back. State that a job shares with other code
/// must stay usable if the job panics at any point.
pub(crate) async fn catch_panic<T>(future: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    AssertUnwindSafe(future)
        .catch_unwind()
        .await
        .unwrap_or_else(|panic| Err(Error::Infrastructure(format!("the job crashed: {}", panic_cause(&*panic)))))
}

/// The text of a panic, from what `catch_unwind` returned.
pub(crate) fn panic_cause(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown cause")
}

#[cfg(test)]
mod tests {
    use super::catch_panic;
    use crate::Error;

    /// Panics at `place`, or returns a result.
    async fn crash(place: &str) -> Result<u32, Error> {
        assert!(place != "before the first await", "simulated");
        tokio::task::yield_now().await;
        assert!(place != "after an await", "simulated");
        assert!(place != "with a formatted text", "can't parse {place}");
        if place == "with something else than text" {
            std::panic::panic_any(7_u32);
        }
        if place == "nowhere, but fails" {
            return Err(Error::Validation("simulated".into()));
        }
        Ok(1)
    }

    #[tokio::test]
    async fn a_panic_is_an_error_with_its_text() {
        for (place, expected) in [
            ("before the first await", "simulated"),
            ("after an await", "simulated"),
            ("with a formatted text", "can't parse with a formatted text"),
            ("with something else than text", "unknown cause"),
        ] {
            let error = catch_panic(crash(place)).await.unwrap_err();

            assert!(matches!(error, Error::Infrastructure(_)), "{place}: {error:?}");
            assert_eq!(error.to_string(), format!("Infrastructure error: the job crashed: {expected}"), "{place}");
        }
    }

    #[tokio::test]
    async fn a_result_is_passed_on() {
        assert_eq!(catch_panic(crash("nowhere")).await.unwrap(), 1);

        let error = catch_panic(crash("nowhere, but fails")).await.unwrap_err();

        assert!(matches!(error, Error::Validation(_)), "{error:?}");
    }
}
