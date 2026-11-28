//! Orderly shutdown.
//!
//! When the daemon is told to stop it stops taking new work and lets what is
//! in flight finish, up to a deadline. Requests still running at the deadline
//! are ended on purpose: a streaming response is given a final `event: error`
//! so the client can tell a cut-off reply from a complete one, which a bare
//! disconnect does not say and some clients read as success.
//!
//! The "deadline reached" signal is process-wide. There is one daemon per
//! process, every streaming response has to be able to hear it, and threading
//! a handle through every handler's state for a signal that is raised at most
//! once in the life of the process would cost more than it explains.

use axum::response::sse::Event;
use futures_core::Stream;
use std::sync::LazyLock;
use tokio::sync::watch;

static HARD_STOP: LazyLock<watch::Sender<bool>> = LazyLock::new(|| watch::channel(false).0);

/// Tell every streaming response to end now. Called when the drain deadline
/// passes with requests still in flight.
pub fn end_streams_now() {
    HARD_STOP.send_replace(true);
}

/// The frame a streaming response ends with when the daemon stops under it.
/// Same shape as the in-band error a mid-stream peer failure produces.
fn shutdown_event() -> Event {
    Event::default().event("error").data(
        serde_json::json!({
            "error": {
                "message": "The server shut down before this response finished",
                "type": "server_shutdown",
            }
        })
        .to_string(),
    )
}

/// Pass `stream` through until it ends or the daemon's drain deadline passes,
/// whichever is first. In the second case one error event is appended and
/// the stream ends there.
pub fn until_shutdown<S, E>(stream: S) -> impl Stream<Item = Result<Event, E>>
where
    S: Stream<Item = Result<Event, E>>,
{
    until(stream, HARD_STOP.subscribe())
}

fn until<S, E>(stream: S, mut stop: watch::Receiver<bool>) -> impl Stream<Item = Result<Event, E>>
where
    S: Stream<Item = Result<Event, E>>,
{
    async_stream::stream! {
        use tokio_stream::StreamExt;
        tokio::pin!(stream);
        loop {
            if *stop.borrow() {
                yield Ok(shutdown_event());
                break;
            }
            tokio::select! {
                item = stream.next() => match item {
                    Some(item) => yield item,
                    None => break,
                },
                // A closed channel cannot happen (the sender is a static),
                // and if it somehow did, ending the stream is the safe side.
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        yield Ok(shutdown_event());
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::convert::Infallible;
    use tokio_stream::StreamExt;

    fn data(event: &Result<Event, Infallible>) -> String {
        // Event has no accessor for its payload; its Debug form carries it.
        format!("{event:?}")
    }

    #[tokio::test]
    async fn a_stream_that_finishes_first_is_passed_through_untouched() {
        let (_tx, rx) = watch::channel(false);
        let inner = tokio_stream::iter(vec![
            Ok::<_, Infallible>(Event::default().data("one")),
            Ok(Event::default().data("two")),
        ]);
        let out: Vec<_> = until(inner, rx).collect().await;
        assert_eq!(out.len(), 2, "no shutdown frame on a normal finish");
        assert!(data(&out[1]).contains("two"));
    }

    #[tokio::test]
    async fn a_stream_cut_off_by_shutdown_ends_with_an_error_event() {
        let (tx, rx) = watch::channel(false);
        // One item, then silence: a generation still in progress.
        let inner = tokio_stream::iter(vec![Ok::<_, Infallible>(Event::default().data("one"))])
            .chain(tokio_stream::pending());
        let out = until(inner, rx);
        tokio::pin!(out);

        assert!(data(&out.next().await.unwrap()).contains("one"));
        tx.send(true).unwrap();
        let last = out.next().await.expect("a final frame");
        let text = data(&last);
        assert!(text.contains("error"), "{text}");
        assert!(text.contains("server_shutdown"), "{text}");
        assert!(out.next().await.is_none(), "and nothing after it");
    }

    #[tokio::test]
    async fn a_stream_started_after_the_deadline_ends_at_once() {
        let (tx, rx) = watch::channel(false);
        tx.send(true).unwrap();
        let inner = tokio_stream::pending::<Result<Event, Infallible>>();
        let out: Vec<_> = until(inner, rx).collect().await;
        assert_eq!(out.len(), 1);
        assert!(data(&out[0]).contains("server_shutdown"));
    }
}
