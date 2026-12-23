use std::collections::HashMap;
use std::path::PathBuf;

use niri_ipc::PickedColor;
use zbus::{fdo, interface, OwnedVariant, Variant};

use super::{request_name, Start};

pub struct Screenshot {
    to_niri: calloop::channel::Sender<ScreenshotToNiri>,
}

pub enum ScreenshotToNiri {
    TakeScreenshot {
        include_cursor: bool,
        /// Dropped without sending if the screenshot fails.
        reply: async_channel::Sender<PathBuf>,
    },
    PickColor(async_channel::Sender<Option<PickedColor>>),
}

#[interface(name = "org.gnome.Shell.Screenshot")]
impl Screenshot {
    async fn screenshot(
        &self,
        include_cursor: bool,
        _flash: bool,
        _filename: PathBuf,
    ) -> fdo::Result<(bool, PathBuf)> {
        let (reply, rx) = async_channel::bounded(1);
        let msg = ScreenshotToNiri::TakeScreenshot {
            include_cursor,
            reply,
        };
        if let Err(err) = self.to_niri.send(msg) {
            warn!("error sending message to niri: {err:?}");
            return Err(fdo::Error::Failed("internal error".to_owned()));
        }

        let Ok(filename) = rx.recv().await else {
            return Err(fdo::Error::Failed("error taking screenshot".to_owned()));
        };

        Ok((true, filename))
    }

    async fn pick_color(&self) -> fdo::Result<HashMap<String, OwnedVariant>> {
        let (tx, rx) = async_channel::bounded(1);
        if let Err(err) = self.to_niri.send(ScreenshotToNiri::PickColor(tx)) {
            warn!("error sending pick color message to niri: {err:?}");
            return Err(fdo::Error::Failed("internal error".to_owned()));
        }

        let color = match rx.recv().await {
            Ok(Some(color)) => color,
            Ok(None) => {
                return Err(fdo::Error::Failed("no color picked".to_owned()));
            }
            Err(err) => {
                warn!("error receiving message from niri: {err:?}");
                return Err(fdo::Error::Failed("internal error".to_owned()));
            }
        };

        let mut result = HashMap::new();
        let [r, g, b] = color.rgb;
        result.insert(
            "color".to_string(),
            OwnedVariant::try_from(Variant::from((r, g, b))).unwrap(),
        );

        Ok(result)
    }
}

impl Screenshot {
    pub fn new(to_niri: calloop::channel::Sender<ScreenshotToNiri>) -> Self {
        Self { to_niri }
    }
}

impl Start for Screenshot {
    async fn start(self, monitor: bool) -> anyhow::Result<zbus::Connection> {
        let conn = zbus::Connection::session().await?;
        conn.object_server()
            .at("/org/gnome/Shell/Screenshot", self)
            .await?;
        request_name(&conn, "org.gnome.Shell.Screenshot", monitor).await?;

        Ok(conn)
    }
}
