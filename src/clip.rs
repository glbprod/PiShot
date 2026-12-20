//! Presse-papiers multi-formats via wlr-data-control.
//!
//! Le processus principal se relance en arrière-plan (`pishot --serve-clip [CHEMIN]`,
//! PNG sur l'entrée standard). Ce serveur propose à la fois l'image et, s'il y a un
//! fichier, son chemin : chaque application colle le format qui lui convient
//! (terminal → chemin, éditeur d'image → image, gestionnaire de fichiers → fichier).
//! Il s'arrête dès qu'une autre copie le remplace.

use std::{
    fs::File,
    io::{Read, Write},
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

use wayland_client::{
    event_created_child,
    globals::{registry_queue_init, GlobalListContents},
    protocol::{wl_registry, wl_seat},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

pub const MANAGER: &str = "zwlr_data_control_manager_v1";

const TEXT_TYPES: &[&str] = &["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING", "TEXT"];
const URI_TYPE: &str = "text/uri-list";
const PNG_TYPE: &str = "image/png";

/// Lance le serveur de presse-papiers en tâche de fond et lui transmet l'image.
pub fn spawn(png: &[u8], path: Option<&Path>) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = Command::new(exe);
    cmd.arg("--serve-clip");
    if let Some(p) = path {
        cmd.arg(p);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Groupe à part : survit à la fin de pishot et au raccourci qui l'a lancé.
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    child.stdin.take().unwrap().write_all(png).map_err(|e| e.to_string())?;
    Ok(())
}

/// `file:///chemin` avec les octets spéciaux encodés en %XX.
fn file_uri(path: &str) -> String {
    let mut s = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

struct Server {
    png: Vec<u8>,
    path: Option<String>,
    done: bool,
}

impl Server {
    fn data_for(&self, mime: &str) -> Option<Vec<u8>> {
        match (mime, &self.path) {
            (PNG_TYPE, _) => Some(self.png.clone()),
            (URI_TYPE, Some(p)) => Some(format!("{}\r\n", file_uri(p)).into_bytes()),
            (m, Some(p)) if TEXT_TYPES.contains(&m) => Some(p.clone().into_bytes()),
            _ => None,
        }
    }
}

/// Point d'entrée de `pishot --serve-clip [CHEMIN]`.
pub fn serve(path: Option<String>) -> Result<(), String> {
    let mut png = Vec::new();
    std::io::stdin().read_to_end(&mut png).map_err(|e| e.to_string())?;

    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let (globals, mut queue) = registry_queue_init::<Server>(&conn).map_err(|e| e.to_string())?;
    let qh = queue.handle();
    let manager: ZwlrDataControlManagerV1 = globals.bind(&qh, 1..=2, ()).map_err(|_| format!("{MANAGER} absent"))?;
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=1, ()).map_err(|_| "wl_seat absent")?;

    let device = manager.get_data_device(&seat, &qh, ());
    let source = manager.create_data_source(&qh, ());
    if path.is_some() {
        for t in TEXT_TYPES {
            source.offer(t.to_string());
        }
        source.offer(URI_TYPE.into());
    }
    source.offer(PNG_TYPE.into());
    device.set_selection(Some(&source));

    let mut server = Server { png, path, done: false };
    while !server.done {
        queue.blocking_dispatch(&mut server).map_err(|e| e.to_string())?;
    }
    Ok(())
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Server {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<wl_seat::WlSeat, ()> for Server {
    fn event(_: &mut Self, _: &wl_seat::WlSeat, _: wl_seat::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ZwlrDataControlManagerV1, ()> for Server {
    fn event(_: &mut Self, _: &ZwlrDataControlManagerV1, _: <ZwlrDataControlManagerV1 as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for Server {
    fn event(state: &mut Self, _: &ZwlrDataControlDeviceV1, event: zwlr_data_control_device_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            // Offres des autres clients (dont la nôtre en retour) : on ne lit rien.
            zwlr_data_control_device_v1::Event::Selection { id: Some(offer) }
            | zwlr_data_control_device_v1::Event::PrimarySelection { id: Some(offer) } => offer.destroy(),
            zwlr_data_control_device_v1::Event::Finished => state.done = true,
            _ => {}
        }
    }

    event_created_child!(Server, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for Server {
    fn event(_: &mut Self, _: &ZwlrDataControlOfferV1, _: zwlr_data_control_offer_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<ZwlrDataControlSourceV1, ()> for Server {
    fn event(state: &mut Self, source: &ZwlrDataControlSourceV1, event: zwlr_data_control_source_v1::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                if let Some(data) = state.data_for(&mime_type) {
                    // Rust ignore SIGPIPE : un lecteur qui abandonne donne juste une erreur.
                    let _ = File::from(fd).write_all(&data);
                }
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                source.destroy();
                state.done = true;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_encoding() {
        assert_eq!(file_uri("/home/glb/Partage/Captures/a b é.png"), "file:///home/glb/Partage/Captures/a%20b%20%C3%A9.png");
    }

    #[test]
    fn formats_offered() {
        let s = Server { png: vec![1, 2], path: Some("/x/y.png".into()), done: false };
        assert_eq!(s.data_for("text/plain;charset=utf-8").unwrap(), b"/x/y.png");
        assert_eq!(s.data_for("text/uri-list").unwrap(), b"file:///x/y.png\r\n");
        assert_eq!(s.data_for("image/png").unwrap(), vec![1, 2]);
        let no_file = Server { png: vec![1], path: None, done: false };
        assert!(no_file.data_for("text/plain").is_none());
    }
}
