//! Infallible HTTP upgrade fixture adapter for integration-test crates.
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response,
};

pub(crate) struct FixtureCallback<F>(F);

pub(crate) fn fixture_callback<F>(callback: F) -> FixtureCallback<F>
where
    F: FnOnce(&Request, Response) -> Response,
{
    FixtureCallback(callback)
}

impl<F> Callback for FixtureCallback<F>
where
    F: FnOnce(&Request, Response) -> Response,
{
    #[allow(
        clippy::result_large_err,
        reason = "tungstenite Callback mandates ErrorResponse; this integration fixture adapter returns Ok only"
    )]
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        Ok((self.0)(request, response))
    }
}
