extern crate log;
mod client_config;
mod server_tls;
pub use server_tls::{ServerTlsConfig, ServerTlsError};
mod client_init;
mod client_manager;
mod client_traits;
#[cfg(not(target_os = "android"))]
mod my_log;
// Desktop diagnostics refer to a host file and may format request bodies.
// Never open a diagnostics file or format a media request on the phone.
#[cfg(target_os = "android")]
mod my_log {
    pub fn init() {}
    pub fn debug(_: impl std::fmt::Debug) {}
    pub fn log(_: &str) {}
}
mod thread_controller;

pub use crate::client_config::{ClientConfig, ConnexionInfos};
pub use crate::client_manager::Http3ClientManager;
pub use crate::client_manager::ReqStatus;
pub use crate::client_manager::{BodyType, ClientRequestManager, ContentType, H3Method};
pub use crate::client_manager::{ProgressTracker, RequestEvent, RequestEventListener};
pub use crate::client_traits::IntoBodyReq;
pub use crate::client_traits::Json;
pub use client_manager::{
    CompletedResponse, KeepAlive, StreamEvent, StreamReqId, WaitPeerResponse,
};
