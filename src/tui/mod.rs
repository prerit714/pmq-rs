//! The terminal UI.

use anyhow::Result;
use tokio::sync::mpsc;

use crate::daemon::{self, Config};
use crate::protocol::Action;
use crate::util::{Shutdown, ShutdownHandle};

pub async fn serve(
    config: Config,
    _act: mpsc::Sender<Action>,
    actions: mpsc::Receiver<Action>,
    _stop: ShutdownHandle,
    stopped: Shutdown,
) -> Result<()> {
    daemon::run(config, Some(actions), stopped).await
}
