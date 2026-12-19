pub use queue_builder::{ResponseChannel, ResponseHead, ResponseQueue};
pub use response_builder::PartialResponse;
pub use response_builder::{
    CompletedResponse, DownloadProgressStatus, Http3Response, ReqStatus, UploadProgressStatus,
    WaitPeerResponse,
};
pub use response_mngr::ResponseManager;
mod registration;
pub(crate) use registration::{PreparedResponse, ResponseRegistration};

#[cfg(test)]
mod stream_error_tests;
#[cfg(test)]
mod ordinary_error_tests;

struct ResponseSubmission {
    epoch: u64,
    response: PartialResponse,
}

mod response_mngr {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use uuid::Uuid;

    use crate::{
        client_manager::request_manager::Http3RequestBuilder, thread_controller::ThreadController,
    };

    use super::*;

    pub struct ResponseManager {
        epoch: Arc<std::sync::atomic::AtomicU64>,
        partials: Arc<Mutex<HashMap<(u64, String), PartialResponse>>>,
        response_queue: ResponseQueue,
        partial_response_channel: (
            crossbeam::channel::Sender<ResponseSubmission>,
            crossbeam::channel::Receiver<ResponseSubmission>,
        ),
        is_running: Arc<Mutex<bool>>,
        thread_controller: ThreadController,
        request_builder: Arc<Mutex<HashMap<Uuid, Http3RequestBuilder>>>,
    }
    impl ResponseManager {
        pub fn new(
            response_queue: ResponseQueue,
            thread_controller: &ThreadController,
            request_builder: &Arc<Mutex<HashMap<Uuid, Http3RequestBuilder>>>,
        ) -> Self {
            Self {
                epoch: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                partials: Arc::new(Mutex::new(HashMap::new())),
                response_queue,
                partial_response_channel: crossbeam::channel::unbounded(),
                is_running: Arc::new(Mutex::new(false)),
                thread_controller: thread_controller.clone(),
                request_builder: request_builder.clone(),
            }
        }
        ///
        ///Process incoming response from the peer
        pub fn run(&self) {
            let guard = &mut *self.is_running.lock().unwrap();
            if !*guard {
                println!("starting a new client !!");
                response_manager_worker::run(
                    self.response_queue.clone(),
                    PartialResponseReceiver::new(
                        self.partial_response_channel.1.clone(),
                        &self.thread_controller,
                    ),
                    &self.thread_controller,
                    &self.request_builder,
                    self.partials.clone(),
                    self.epoch.clone(),
                );
                *guard = true;
            }
        }
        pub fn stop(&self) {
            // Capture the retiring builders before locking responses. Opening a
            // stream can hold the builder lock while QUIC registers its response.
            // There is no later global clear that could erase a new builder.
            let retired_builders = std::mem::take(&mut *self.request_builder.lock().unwrap());
            let retired_responses = {
                let mut partials = self.partials.lock().unwrap();
                self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                std::mem::take(&mut *partials)
            };
            drop(retired_responses);
            drop(retired_builders);
        }
        pub(crate) fn prepare(
            &self,
            generation: Arc<std::sync::atomic::AtomicU64>,
            path: &str,
            subscribers: Vec<Arc<dyn crate::RequestEventListener + Send + Sync>>,
            stream: Option<crate::client_manager::persistant_stream::StreamSub>,
            request_id: Uuid,
        ) -> PreparedResponse {
            PreparedResponse::new(
                self.partials.clone(),
                self.epoch.clone(),
                self.thread_controller.clone(),
                generation,
                path,
                subscribers,
                stream,
                request_id,
            )
        }
        // Get the handle to submit PartialResponse to the response manager.
        pub fn submitter(&self) -> PartialResponseSubmitter {
            PartialResponseSubmitter {
                epoch: self.epoch.load(std::sync::atomic::Ordering::Acquire),
                sender: self.partial_response_channel.0.clone(),
            }
        }
    }
    #[cfg(test)]
    mod registration_stop_tests {
        use super::*;
        use crate::client_manager::request_manager::Http3RequestPrep;
        use std::{
            sync::atomic::AtomicU64,
            time::{Duration, Instant},
        };
        const WAIT: Duration = Duration::from_secs(1);
        fn wait_until(mut predicate: impl FnMut() -> bool) {
            let deadline = Instant::now() + WAIT;
            while !predicate() {
                assert!(
                    Instant::now() < deadline,
                    "stop did not reach its checkpoint"
                );
                std::thread::yield_now();
            }
        }
        #[test]
        fn stop_captures_builders_before_responses_and_preserves_later_injections() {
            let controller = ThreadController::new("stop-registration");
            let builders = Arc::new(Mutex::new(HashMap::new()));
            let old_id = Uuid::new_v4();
            builders
                .lock()
                .unwrap()
                .insert(old_id, Http3RequestPrep::new(None, old_id));
            let channel = ResponseChannel::new(&controller);
            let manager = ResponseManager::new(channel.get_queue(), &controller, &builders);
            let generation = Arc::new(AtomicU64::new(1));
            let old = manager.prepare(generation.clone(), "/old", vec![], None, old_id);
            controller.switch_off();
            // The lock deterministically prevents retirement of responses while
            // allowing stop's earlier ownership capture of the builder map.
            let partials = manager.partials.lock().unwrap();
            let stopped = manager.clone();
            let (sender, receiver) = crossbeam::channel::bounded(1);
            let worker = std::thread::spawn(move || {
                stopped.stop();
                sender.send(()).unwrap();
            });
            wait_until(|| builders.lock().unwrap().is_empty());
            let injected_id = Uuid::new_v4();
            builders
                .lock()
                .unwrap()
                .insert(injected_id, Http3RequestPrep::new(None, injected_id));
            drop(partials);
            receiver.recv_timeout(WAIT).unwrap();
            worker.join().unwrap();
            assert!(builders.lock().unwrap().contains_key(&injected_id));
            assert!(!builders.lock().unwrap().contains_key(&old_id));
            assert!(old.registration().bind(&(0, "old".into()), 1).is_err());
            assert!(manager.partials.lock().unwrap().is_empty());
            // Injection above was outside admission. Only now admit a genuine
            // new generation, and prove it remains usable after completed stop.
            generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            controller.reset();
            let fresh = manager.prepare(generation, "/new", vec![], None, Uuid::new_v4());
            fresh.registration().bind(&(0, "new".into()), 2).unwrap();
            assert_eq!(manager.partials.lock().unwrap().len(), 1);
            drop(old);
            assert_eq!(manager.partials.lock().unwrap().len(), 1);
            drop(fresh);
            assert!(manager.partials.lock().unwrap().is_empty());
        }
        #[test]
        fn closed_admission_releases_a_builder_waiting_for_stream_confirmation() {
            let controller = ThreadController::new("closing-open");
            let builders = Arc::new(Mutex::new(HashMap::new()));
            let channel = ResponseChannel::new(&controller);
            let manager = ResponseManager::new(channel.get_queue(), &controller, &builders);
            let prepared = manager.prepare(
                Arc::new(AtomicU64::new(1)),
                "/open",
                vec![],
                None,
                Uuid::new_v4(),
            );
            let (sender, received) = crossbeam::channel::bounded(1);
            let mut header =
                crate::client_manager::request_manager::HeaderRequest::new(true, sender);
            header.set_registration(prepared.registration());
            let held_builder = builders.lock().unwrap();
            controller.switch_off();
            let stop = manager.clone();
            let (done, stopped) = crossbeam::channel::bounded(1);
            let worker = std::thread::spawn(move || {
                stop.stop();
                done.send(()).unwrap();
            });
            assert!(header.finish_open(0, "closed", 1).is_err());
            header.cancel_registration();
            drop(header);
            assert!(received.recv_timeout(WAIT).is_err());
            drop(prepared);
            drop(held_builder);
            stopped.recv_timeout(WAIT).unwrap();
            worker.join().unwrap();
            assert!(manager.partials.lock().unwrap().is_empty());
        }
    }

    impl Clone for ResponseManager {
        fn clone(&self) -> Self {
            Self {
                epoch: self.epoch.clone(),
                partials: self.partials.clone(),
                response_queue: self.response_queue.clone(),
                is_running: self.is_running.clone(),
                partial_response_channel: self.partial_response_channel.clone(),
                thread_controller: self.thread_controller.clone(),
                request_builder: self.request_builder.clone(),
            }
        }
    }
    pub struct PartialResponseReceiver {
        receiver: crossbeam::channel::Receiver<ResponseSubmission>,
    }
    impl PartialResponseReceiver {
        pub(super) fn recv(&self) -> Result<ResponseSubmission, crossbeam::channel::RecvError> {
            self.receiver.recv()
        }
        pub fn new(
            receiver: crossbeam::channel::Receiver<ResponseSubmission>,
            _thread_controller: &ThreadController,
        ) -> PartialResponseReceiver {
            PartialResponseReceiver { receiver }
        }
    }
    pub struct PartialResponseSubmitter {
        epoch: u64,
        sender: crossbeam::channel::Sender<ResponseSubmission>,
    }
    impl PartialResponseSubmitter {
        ///
        ///Submit the Empty PartialResponse.
        ///
        pub fn submit(
            &self,
            partial_response: PartialResponse,
        ) -> Result<(), crossbeam::channel::SendError<PartialResponse>> {
            self.sender
                .send(ResponseSubmission {
                    epoch: self.epoch,
                    response: partial_response,
                })
                .map_err(|e| crossbeam::channel::SendError(e.0.response))
        }
    }
}
mod queue_builder {
    use crate::thread_controller::ThreadController;

    use super::*;

    #[derive(Clone)]
    pub struct ResponseChannel {
        channel: (
            crossbeam::channel::Sender<Http3Response>,
            crossbeam::channel::Receiver<Http3Response>,
        ),
        thread_controller: ThreadController,
    }
    pub struct ResponseHead {
        head: crossbeam::channel::Sender<Http3Response>,
    }
    impl ResponseHead {
        ///
        ///This is the fifo channel that send every response to the response manager unit.
        ///
        pub fn send_response(
            &self,
            response: Http3Response,
        ) -> Result<(), crossbeam::channel::SendError<Http3Response>> {
            self.head.send(response)
        }
    }
    impl Clone for ResponseHead {
        fn clone(&self) -> Self {
            Self {
                head: self.head.clone(),
            }
        }
    }

    ///
    ///The end of the queue that pull Response from the client
    ///
    ///
    pub struct ResponseQueue {
        queue: crossbeam::channel::Receiver<Http3Response>,
        thread_controller: ThreadController,
    }
    impl ResponseQueue {
        pub fn pop_response(&self) -> Result<Http3Response, crossbeam::channel::RecvError> {
            self.queue.recv()
        }
    }

    impl Clone for ResponseQueue {
        fn clone(&self) -> Self {
            Self {
                queue: self.queue.clone(),
                thread_controller: self.thread_controller.clone(),
            }
        }
    }

    impl ResponseChannel {
        pub fn new(thread_controller: &ThreadController) -> Self {
            Self {
                channel: crossbeam::channel::unbounded(),
                thread_controller: thread_controller.clone(),
            }
        }
        pub fn get_head(&self) -> ResponseHead {
            ResponseHead {
                head: self.channel.0.clone(),
            }
        }
        pub fn get_queue(&self) -> ResponseQueue {
            ResponseQueue {
                queue: self.channel.1.clone(),
                thread_controller: self.thread_controller.clone(),
            }
        }
    }
}

mod response_builder {
    use std::{
        fmt::{Debug, Display},
        sync::Arc,
        time::{Duration, Instant},
        usize,
    };

    use crossbeam::channel::RecvError;
    use log::{debug, error, info, trace, warn};
    use mio::net::UnixDatagram;
    use notify_rust::Notification;
    use quiche::h3::{self, Header, NameValue};
    use serde::{Deserialize, Serialize};
    use stream_framer::{FrameParser, ParsedStreamData};
    use uuid::Uuid;

    use crate::{
        RequestEventListener,
        client_manager::persistant_stream::StreamSub,
        my_log,
        thread_controller::{self, ThreadController},
    };

    use self::partial_response_impl::{handle_down_stream, respond_once};

    pub struct DownloadProgressStatus {
        req_path: String,
        request_uuid: Uuid,
        progress: f32,
        total: usize,
        received: usize,
    }
    impl Display for DownloadProgressStatus {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "percentage_completed [{}] || written/total [{}/{}]",
                self.progress, self.received, self.total
            )
        }
    }
    impl DownloadProgressStatus {
        pub fn new(
            req_path: &str,
            request_uuid: Uuid,
            received: usize,
            total: usize,
            percentage_completed: f32,
        ) -> Self {
            let value = if percentage_completed > 1.0 {
                1.0
            } else {
                percentage_completed
            };

            Self {
                req_path: req_path.to_string(),
                request_uuid,
                progress: value,
                total,
                received,
            }
        }
        pub fn uuid(&self) -> Uuid {
            self.request_uuid
        }
        pub fn req_path(&self) -> String {
            self.req_path.to_owned()
        }
        pub fn progress(&self) -> f32 {
            self.progress as f32
        }
    }

    #[derive(Clone)]
    pub struct UploadProgressStatus {
        request_uuid: Uuid,
        req_path: String,
        completed: f32,
        total: usize,
        received: usize,
    }
    impl Display for UploadProgressStatus {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "percentage_completed [{}] || written/total [{}/{}]",
                self.completed, self.received, self.completed
            )
        }
    }
    impl UploadProgressStatus {
        pub fn new(
            req_path: &str,
            request_uuid: Uuid,
            received: usize,
            total: usize,
            percentage_completed: f32,
        ) -> Self {
            let value = if percentage_completed > 1.0 {
                1.0
            } else {
                percentage_completed
            };

            Self {
                req_path: req_path.to_string(),
                request_uuid,
                completed: value,
                total,
                received,
            }
        }
        pub fn uuid(&self) -> Uuid {
            self.request_uuid
        }
        pub fn req_path(&self) -> String {
            self.req_path.to_owned()
        }
        pub fn from_bytes(req_path: &str, request_uuid: Uuid, bytes: &[u8]) -> Option<Self> {
            let mut progress: Option<f32> = None;
            let mut written = 0usize;
            let mut total = 0usize;
            for key in String::from_utf8_lossy(bytes).split("%&") {
                if let Some((label, value)) = key.split_once("=") {
                    if label == "progress" {
                        if let Ok(progress_value) = value.parse::<f32>() {
                            progress = Some(progress_value);
                        }
                    }
                    if label == "written" {
                        if let Ok(w) = value.parse::<usize>() {
                            written = w;
                        }
                    }
                    if label == "total" {
                        if let Ok(w) = value.parse::<usize>() {
                            total = w;
                        }
                    }
                }
            }

            if let Some(value) = progress {
                Some(UploadProgressStatus::new(
                    req_path,
                    request_uuid,
                    written,
                    total,
                    value,
                ))
            } else {
                None
            }
        }
        pub fn progress(&self) -> f32 {
            self.completed
        }
    }

    pub struct CompletedResponse {
        headers: Vec<h3::Header>,
        #[allow(warnings)]
        stream_id: u64,
        data: Vec<u8>,
    }
    impl Display for CompletedResponse {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "[{:#?}]\n data length : {} bytes\n",
                self.headers,
                self.data.len()
            )
        }
    }

    pub enum ReqStatus {
        Success {
            stream_id: u64,
            headers: Vec<h3::Header>,
            data: Option<Vec<u8>>,
        },
        Error {
            stream_id: u64,
            headers: Vec<h3::Header>,
            data: Option<Vec<u8>>,
        },
        None,
    }

    impl CompletedResponse {
        pub fn new(stream_id: u64, headers: Vec<h3::Header>, data: Vec<u8>) -> Self {
            Self {
                headers,
                stream_id,
                data,
            }
        }
        pub fn as_data(&self) -> &[u8] {
            &self.data
        }
        pub fn status_code(&self) -> Option<Vec<u8>> {
            if let Some(status) = self.headers.iter().find(|hdr| hdr.name() == b":status") {
                Some(status.value().to_vec())
            } else {
                None
            }
        }
        pub fn raw_data(&mut self) -> Vec<u8> {
            std::mem::replace(&mut self.data, Vec::with_capacity(1))
        }
        pub fn status(&mut self) -> ReqStatus {
            if let Some(status) = self.headers.iter().find(|hdr| hdr.name() == b":status") {
                if status.value() == b"200" || status.value() == b"201" {
                    ReqStatus::Success {
                        stream_id: self.stream_id,
                        headers: std::mem::replace(&mut self.headers, vec![]),
                        data: if self.data.is_empty() {
                            None
                        } else {
                            Some(std::mem::replace(&mut self.data, vec![]))
                        },
                    }
                } else {
                    ReqStatus::Error {
                        stream_id: self.stream_id,
                        headers: std::mem::replace(&mut self.headers, vec![]),
                        data: if self.data.is_empty() {
                            None
                        } else {
                            Some(std::mem::replace(&mut self.data, vec![]))
                        },
                    }
                }
            } else {
                ReqStatus::None
            }
        }
        pub fn has_body(&self) -> bool {
            if self.data.is_empty() { false } else { true }
        }
        pub fn is_json(&self) -> bool {
            if let Some(content_type) = self
                .headers()
                .iter()
                .find(|hdr| hdr.name() == b"content-type")
            {
                if content_type.value() == b"application/json" {
                    true
                } else {
                    false
                }
            } else {
                false
            }
        }

        pub fn get_json<'a, T: Deserialize<'a>>(&'a self) -> Result<T, String> {
            if self.is_json() && self.data.len() > 0 {
                return serde_json::from_slice(&self.data).map_err(|e| e.to_string());
            }
            Err("No json".to_string())
        }
        pub fn headers(&self) -> Vec<h3::Header> {
            self.headers.clone()
        }
    }
    ///
    ///
    ///A partial response packet from the server.
    ///
    ///
    pub enum Http3Response {
        Header(Http3ResponseHeader),
        Body(Http3ResponseBody),
    }
    impl Debug for Http3Response {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Body(body) => {
                    let s_i = body.stream_id();
                    let data_len = body.packet.len();
                    write!(
                        f,
                        "body stream_id [{s_i}] : Body packet [{}] bytes",
                        data_len
                    )
                }
                Self::Header(header) => {
                    let s_i = header.stream_id();
                    write!(
                        f,
                        "header stream_id [{s_i}] : header [{:#?}]",
                        header.headers()
                    )
                }
            }
        }
    }
    impl Http3Response {
        pub fn new_body_data(
            stream_id: u64,
            connexion_id: String,
            packet: &[u8],
            end: bool,
        ) -> Self {
            Self::Body(Http3ResponseBody::new(
                stream_id,
                connexion_id,
                packet.to_vec(),
                end,
            ))
        }
        ///
        ///
        /// Return true if this server response comes from a stream open by the server
        /// # Example
        ///
        /// let response: Http3Response::new(7, some_id, &[0], false);
        /// let response_1: Http3Response::new(4, some_id, &[0], false);
        ///
        /// assert!(response.is_progress_status_response());
        /// assert!(!response_1.is_progress_status_response());
        ///
        ///
        ///
        pub fn is_progress_status_response(&self) -> bool {
            match self {
                Self::Header(header) => header.stream_id % 4 == 3,
                Self::Body(body) => body.stream_id % 4 == 3,
            }
        }
        /// Create new header response type.
        /// Boolean indique if end of stream.
        pub fn new_header(
            stream_id: u64,
            connexion_id: String,
            headers: Vec<h3::Header>,
            end: bool,
        ) -> Self {
            Self::Header(Http3ResponseHeader::new(
                stream_id,
                connexion_id,
                headers,
                end,
            ))
        }
        pub fn ids(&self) -> (u64, String) {
            match self {
                Http3Response::Header(headers) => {
                    (headers.stream_id, headers.connexion_id.to_owned())
                }
                Http3Response::Body(body) => (body.stream_id, body.connexion_id.to_owned()),
            }
        }
        pub fn stream_id(&self) -> u64 {
            match self {
                Http3Response::Header(headers) => headers.stream_id,
                Http3Response::Body(body) => body.stream_id,
            }
        }
        pub fn connexion_id(&self) -> &String {
            match self {
                Http3Response::Header(headers) => &headers.connexion_id,
                Http3Response::Body(body) => &body.connexion_id,
            }
        }
        pub fn headers(&self) -> Option<Vec<h3::Header>> {
            match self {
                Http3Response::Header(_headers) => {
                    debug!("Not a body, is an header variant");
                    None
                }

                Http3Response::Body(_) => None,
            }
        }
        pub fn packet(&self) -> Option<&[u8]> {
            match self {
                Http3Response::Header(_) => {
                    debug!("Not a body, is an header variant");
                    None
                }

                Http3Response::Body(body) => Some(&body.packet[..]),
            }
        }
        pub fn len(&self) -> Option<usize> {
            match self {
                Http3Response::Header(_) => None,
                Http3Response::Body(body) => Some(body.packet.len()),
            }
        }
        pub fn is_end(&self) -> bool {
            match self {
                Http3Response::Header(headers) => headers.end,
                Http3Response::Body(body) => body.end,
            }
        }
    }
    pub struct Http3ResponseHeader {
        stream_id: u64,
        connexion_id: String,
        headers: Vec<h3::Header>,
        end: bool,
    }
    impl Http3ResponseHeader {
        pub fn new(
            stream_id: u64,
            connexion_id: String,
            headers: Vec<h3::Header>,
            end: bool,
        ) -> Self {
            Self {
                stream_id,
                connexion_id,
                headers,
                end,
            }
        }
        pub fn ids(&self) -> (u64, String) {
            (self.stream_id, self.connexion_id.to_owned())
        }
        pub fn stream_id(&self) -> u64 {
            self.stream_id
        }
        pub fn connexion_id(&self) -> &String {
            &self.connexion_id
        }
        pub fn headers(&self) -> &Vec<Header> {
            &self.headers
        }
        pub fn is_end(&self) -> bool {
            self.end
        }
    }
    pub struct Http3ResponseBody {
        stream_id: u64,
        connexion_id: String,
        packet: Vec<u8>,
        #[allow(warnings)]
        packet_count: usize,
        end: bool,
    }
    impl Http3ResponseBody {
        pub fn new(stream_id: u64, connexion_id: String, packet: Vec<u8>, end: bool) -> Self {
            Self {
                stream_id,
                connexion_id,
                packet,
                packet_count: 0,
                end,
            }
        }
        pub fn body_type(&self, req_path: &str, req_uuid: Uuid) -> BodyType {
            BodyType::parse_packet(&self.packet, req_path, req_uuid)
        }
        pub fn ids(&self) -> (u64, String) {
            (self.stream_id, self.connexion_id.to_owned())
        }
        pub fn stream_id(&self) -> u64 {
            self.stream_id
        }
        pub fn connexion_id(&self) -> &String {
            &self.connexion_id
        }
        pub fn packet(&self) -> &[u8] {
            &self.packet[..]
        }
        pub fn len(&self) -> usize {
            self.packet.len()
        }
        pub fn is_end(&self) -> bool {
            self.end
        }
    }

    pub enum BodyType<'a> {
        UploadProgressStatusBody(UploadProgressStatus),
        Packet(&'a [u8]),
        Err(()),
    }
    impl<'a> BodyType<'a> {
        pub fn parse_packet(packet: &'a [u8], req_path: &str, req_uuid: Uuid) -> Self {
            if packet.len() < 4 {
                return Self::Packet(packet);
            }

            let (prefix, suffix) = packet.split_at(4);

            if prefix == b"s??%" {
                if let Some(progress_status) =
                    UploadProgressStatus::from_bytes(req_path, req_uuid, suffix)
                {
                    Self::UploadProgressStatusBody(progress_status)
                } else {
                    Self::Err(())
                }
            } else {
                Self::Packet(packet)
            }
        }
    }

    /// Wait response while blocking, timeout after N Seconds
    #[allow(warnings)]
    pub struct WaitPeerResponse {
        upload: Option<crate::client_manager::uploads::Lease>,
        stream_id: u64,
        connexion_id: String,
        response_channel: crossbeam::channel::Receiver<CompletedResponse>,
        progress_channel: crossbeam::channel::Receiver<UploadProgressStatus>,
        thread_controller: ThreadController,
    }
    impl WaitPeerResponse {
        pub(crate) fn hold_upload(mut self, lease: Option<crate::client_manager::uploads::Lease>) -> Self {
            self.upload = lease;
            self
        }

        pub fn new(
            stream_ids: &(u64, String),
            response_channel: crossbeam::channel::Receiver<CompletedResponse>,
            progress_channel: crossbeam::channel::Receiver<UploadProgressStatus>,
            thread_controller: &ThreadController,
        ) -> WaitPeerResponse {
            WaitPeerResponse {
                upload: None,
                stream_id: stream_ids.0,
                connexion_id: stream_ids.1.to_owned(),
                response_channel,
                progress_channel,
                thread_controller: thread_controller.clone(),
            }
        }
        ///
        ///
        /// With UploadProgressStatus parameter, client can  retrieve some informations on reception status from the server.
        ///
        ///
        ///
        ///
        ///
        ///
        pub fn with_progress_callback(
            self,
            progress_cb: impl Fn(UploadProgressStatus) + Send + 'static,
        ) -> Self {
            let receiver = self.progress_channel.clone();
            std::thread::Builder::new()
                .stack_size(1024 * 10)
                .spawn(move || {
                    while let Ok(progress_status) = receiver.recv() {
                        progress_cb(progress_status);
                    }
                })
                .unwrap();
            self
        }
        pub fn stream_id(&self) -> u64 {
            self.stream_id
        }
        pub fn connexion_id(&self) -> &str {
            self.connexion_id.as_str()
        }
        // TODO impl a max wait, impl a better error handling (distinction between Disconnected and
        // server not responding)
        pub fn wait_response(&self) -> Result<CompletedResponse, crossbeam::channel::RecvError> {
            self.wait_response_with_timeout(Duration::from_secs(30))
        }
        pub fn wait_response_with_timeout(
            &self,
            timeout: Duration,
        ) -> Result<CompletedResponse, crossbeam::channel::RecvError> {
            let result = self.receive(timeout);
            if let Some(upload) = &self.upload {
                upload.release(result.is_err());
            }
            result
        }
        fn receive(&self, timeout: Duration) -> Result<CompletedResponse, crossbeam::channel::RecvError> {
            let started_at = Instant::now();
            trace!(
                "[faces_diag][quic_client][response_wait] start stream_id={} conn_id={} timeout_ms={}",
                self.stream_id,
                self.connexion_id,
                timeout.as_millis()
            );
            while self.thread_controller.is_on() {
                if started_at.elapsed() > timeout {
                    trace!(
                        "[faces_diag][quic_client][response_wait] timeout stream_id={} conn_id={} timeout_ms={} elapsed_ms={}",
                        self.stream_id,
                        self.connexion_id,
                        timeout.as_millis(),
                        started_at.elapsed().as_millis()
                    );
                    return Err(RecvError);
                }
                match self
                    .response_channel
                    .recv_timeout(Duration::from_millis(250))
                {
                    Ok(res) => {
                        trace!(
                            "[faces_diag][quic_client][response_wait] completed stream_id={} conn_id={} elapsed_ms={}",
                            self.stream_id,
                            self.connexion_id,
                            started_at.elapsed().as_millis()
                        );
                        return Ok(res);
                    }
                    Err(crossbeam::channel::RecvTimeoutError::Timeout) => continue,
                    Err(crossbeam::channel::RecvTimeoutError::Disconnected) => {
                        trace!(
                            "[faces_diag][quic_client][response_wait] channel_disconnected stream_id={} conn_id={} elapsed_ms={}",
                            self.stream_id,
                            self.connexion_id,
                            started_at.elapsed().as_millis()
                        );
                        return Err(RecvError);
                    }
                };
            }
            trace!(
                "[faces_diag][quic_client][response_wait] client_shutdown stream_id={} conn_id={} elapsed_ms={}",
                self.stream_id,
                self.connexion_id,
                started_at.elapsed().as_millis()
            );
            Err(crossbeam::channel::RecvError)
        }
    }
    type MessageLen = usize;
    pub struct PartialResponse {
        stream_id: u64,
        connexion_id: String,
        request_uuid: Uuid,
        req_path: String,
        streamable: Option<StreamSub>,
        completed: bool,
        event_subscriber: Vec<Arc<dyn RequestEventListener + 'static + Send + Sync>>,
        headers: Option<Vec<h3::Header>>,
        content_length: Option<usize>,
        stream_body_len: Option<Vec<usize>>,
        stream_data: Vec<Vec<u8>>,
        stream_message_count: usize,
        incompleted_stream_data_buffer: Option<(MessageLen, Vec<u8>)>,
        truncated_header_buffer: Option<Vec<u8>>,
        data: Vec<u8>,
        packet_count: usize,
        response_channel: (
            crossbeam::channel::Sender<CompletedResponse>,
            crossbeam::channel::Receiver<CompletedResponse>,
        ),
        progress_channel: (
            crossbeam::channel::Sender<UploadProgressStatus>,
            crossbeam::channel::Receiver<UploadProgressStatus>,
        ),
    }
    impl Debug for PartialResponse {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "Partial response stream_id [{}] | connexion_id [{}] | request_uuid [{}] | headers [{:?}] | ",
                self.stream_id, self.connexion_id, self.request_uuid, self.headers
            )
        }
    }
    impl PartialResponse {
        /// Create a new partial partial response. It is a buffer type that keep track of the
        /// progression of the response.
        /// Create a UUid for this stream for event management purpose in the program that called
        /// this request.
        pub fn new(
            req_path: &str,
            event_subscriber: Vec<Arc<dyn RequestEventListener + 'static + Send + Sync>>,
            stream_ids: &(u64, String),
            request_uuid: Uuid,
        ) -> (
            Self,
            crossbeam::channel::Receiver<CompletedResponse>,
            crossbeam::channel::Receiver<UploadProgressStatus>,
        ) {
            //let request_uuid = Uuid::new_v4();
            let partial_response = Self {
                stream_id: stream_ids.0,
                connexion_id: stream_ids.1.to_owned(),
                request_uuid,
                streamable: None,
                completed: false,
                req_path: req_path.to_string(),
                event_subscriber,
                headers: None,
                content_length: None,
                stream_body_len: None,
                incompleted_stream_data_buffer: None,
                truncated_header_buffer: None,
                stream_message_count: 0,
                packet_count: 0,
                stream_data: vec![],
                data: vec![],
                response_channel: crossbeam::channel::bounded(1),
                progress_channel: crossbeam::channel::bounded(1),
            };
            let response_receiver = partial_response.response_channel.1.clone();
            let progress_receiver = partial_response.progress_channel.1.clone();
            (partial_response, response_receiver, progress_receiver)
        }
        pub(super) fn bind_stream_ids(&mut self, ids: &(u64, String)) {
            self.stream_id = ids.0;
            self.connexion_id = ids.1.clone();
        }
        pub fn get_request_id(&self) -> Uuid {
            self.request_uuid
        }
        /// Create a new partial partial streamable response. It is a buffer type that keep track of the
        /// progression of the response.
        /// Create a UUid for this stream for event management purpose in the program that called
        /// this request.
        ///
        /// # about streamable
        ///
        /// This response type indicates that program handles continuous connexion interactions.
        pub fn new_streamable(
            req_path: &str,
            event_subscriber: Vec<Arc<dyn RequestEventListener + 'static + Send + Sync>>,
            stream_type: StreamSub,
            stream_ids: &(u64, String),
            request_uuid: Uuid,
        ) -> (
            Self,
            crossbeam::channel::Receiver<CompletedResponse>,
            crossbeam::channel::Receiver<UploadProgressStatus>,
        ) {
            //let request_uuid = Uuid::new_v4();
            let partial_response = Self {
                stream_id: stream_ids.0,
                connexion_id: stream_ids.1.to_owned(),
                request_uuid,
                streamable: Some(stream_type),
                completed: false,
                req_path: req_path.to_string(),
                event_subscriber,
                headers: None,
                content_length: None,
                stream_body_len: None,
                incompleted_stream_data_buffer: None,
                truncated_header_buffer: None,
                packet_count: 0,
                stream_message_count: 0,
                stream_data: vec![],
                data: vec![],
                response_channel: crossbeam::channel::bounded(1),
                progress_channel: crossbeam::channel::bounded(1),
            };
            let response_receiver = partial_response.response_channel.1.clone();
            let progress_receiver = partial_response.progress_channel.1.clone();
            (partial_response, response_receiver, progress_receiver)
        }

        pub fn has_partial_stream_body(&self) -> bool {
            !self.data.is_empty()
        }
        // return a possible collection of completed messages.
        pub fn start_new_body_reception(&mut self, data: Vec<u8>) -> Option<Vec<Vec<u8>>> {
            // One new body can contains multiples Header + message
            //

            let mut output: Vec<Vec<u8>> = vec![];

            match data.parse_frame_header(
                self.incompleted_stream_data_buffer.take(),
                self.truncated_header_buffer.take(),
            ) {
                Ok(parsing_res) => {
                    for parsed in parsing_res {
                        match parsed {
                            ParsedStreamData::Completed(data) => {
                                output.push(data);
                            }
                            ParsedStreamData::Incompleted(msg_size, data) => {
                                // this has to be the last in collection.
                                // reserve for the next packet
                                self.incompleted_stream_data_buffer = Some((msg_size, data));
                            }
                            ParsedStreamData::TruncatedHeader(truncated_header) => {
                                // truncated header
                                match &self.truncated_header_buffer {
                                    Some(_partial_hdr) => {}
                                    None => self.truncated_header_buffer = Some(truncated_header),
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    println!("[{:?}]", e);
                }
            }

            if output.is_empty() {
                None
            } else {
                Some(output)
            }
        }
        pub fn _set_content_length(&mut self, content_length: usize) {
            self.content_length = Some(content_length);
        }
        pub fn set_stream_body_len(&mut self, stream_body_len: usize) {
            if let Some(stream_body_lens) = &mut self.stream_body_len {
                stream_body_lens.push(stream_body_len);
            } else {
                self.stream_body_len = Some(vec![stream_body_len]);
            }
        }
        pub fn get_completed_stream_data(&mut self) -> Vec<u8> {
            if !self.stream_data.is_empty() {
                self.stream_data.remove(0)
            } else {
                vec![]
            }
        }

        pub fn has_stream(&self) -> Option<&StreamSub> {
            self.streamable.as_ref()
        }
        pub fn stream_id(&self) -> u64 {
            self.stream_id
        }
        pub fn data_len(&self) -> usize {
            self.data.len()
        }
        pub fn connexion_id(&self) -> &str {
            self.connexion_id.as_str()
        }
        pub fn req_path(&self) -> &str {
            self.req_path.as_str()
        }
        ///
        /// On Http3Response event, this can trigger the CompletedResponse building and sending to
        /// the client, or stack the bytes if a body is being received.
        ///
        /// return true if data is complete
        ///
        pub fn extend_data(&mut self, server_packet: Http3Response) -> bool {
            if self.completed {
                return true;
            }
            let mut can_delete_in_table = false;

            match server_packet {
                Http3Response::Header(headers) => {
                    if let Some(_status_100) = headers
                        .headers()
                        .iter()
                        .find(|hdr| hdr.name() == b":status" && hdr.value() == b"100")
                    {
                        if let Some(progress) = headers
                            .headers()
                            .iter()
                            .find(|hdr| hdr.name() == b"x-progress")
                        {
                            if let Ok(len) =
                                String::from_utf8_lossy(progress.value()).parse::<usize>()
                            {
                                if let Err(e) =
                                    self.progress_channel.0.send(UploadProgressStatus::new(
                                        self.req_path.as_str(),
                                        self.request_uuid,
                                        len,
                                        0,
                                        0.0,
                                    ))
                                {
                                    debug!(
                                        "Error: Failed sending progress status for stream_id [{}] -> [{:?}]",
                                        headers.stream_id(),
                                        e
                                    );
                                }
                            } else {
                                error!("Failed parsing hdr value : not a digit");
                            }
                        }
                        return false;
                    }

                    #[cfg(not(target_os = "android"))]
                    debug!("Headers [{:?}]", headers.headers());
                    self.headers = Some(headers.headers().to_vec());

                    let _content_length = if let Some(content_length) = headers
                        .headers()
                        .iter()
                        .find(|hdr| hdr.name() == b"content-length")
                    {
                        if let Ok(len) =
                            String::from_utf8_lossy(content_length.value()).parse::<usize>()
                        {
                            self.content_length = Some(len);
                        } else {
                            error!("not an digit");
                        };
                    };

                    if headers.is_end() {
                        self.complete_response();
                        can_delete_in_table = true;
                    }
                }
                Http3Response::Body(body) => {
                    if let Some(stream_sub) = self.streamable.clone() {
                        let is_stream_response = self.headers.as_ref().is_some_and(|headers| {
                            headers.iter().any(|header| {
                                header.name() == b":status" && header.value() == b"200"
                            })
                        });
                        if is_stream_response {
                            handle_down_stream(self, body, &stream_sub);
                            return false;
                        }

                        // A rejected stream is an ordinary HTTP response. Its error body
                        // has no notification framing, and FIN completes it even when
                        // Content-Length is absent or zero.
                        self.data.extend_from_slice(body.packet());
                        if body.is_end() {
                            self.complete_response();
                            return true;
                        }
                        return false;
                    }
                    if let Some(headers) = &self.headers {
                        let status = String::from_utf8_lossy(
                            headers
                                .iter()
                                .find(|hdr| hdr.name() == b":status")
                                .unwrap()
                                .value(),
                        )
                        .parse::<usize>()
                        .unwrap();
                        let content_len = headers
                            .iter()
                            .find(|hdr| hdr.name() == b"content-length")
                            .map(|header| {
                                String::from_utf8_lossy(header.value())
                                    .parse::<usize>()
                                    .unwrap_or(0)
                            });

                        if status != 200 && content_len.unwrap_or(0) == 0 {
                            // Middleware errors can legitimately omit a length.
                            // No total is available for progress; FIN is terminal.
                            self.data.extend_from_slice(body.packet());
                            if body.is_end() {
                                self.complete_response();
                                return true;
                            }
                            return false;
                        }

                        respond_once(
                            self,
                            body,
                            status,
                            content_len.unwrap(),
                            &mut can_delete_in_table,
                        );
                        self.completed = can_delete_in_table;
                        return can_delete_in_table;
                    }
                    if let BodyType::UploadProgressStatusBody(progress_status) =
                        body.body_type(self.req_path.as_str(), self.request_uuid)
                    {
                        for sub in &self.event_subscriber {
                            if let Err(e) = sub.on_upload_progress(progress_status.clone()) {
                                error!("Failed to send Upload progress")
                            }
                        }
                        return false;
                    }

                    //debug!("Error : No headers found for body [{}]", body.stream_id());
                }
            }
            can_delete_in_table
        }

        fn complete_response(&mut self) {
            self.completed = true;
            let response = CompletedResponse::new(
                self.stream_id,
                self.headers.take().unwrap_or_default(),
                std::mem::take(&mut self.data),
            );
            if let Err(error) = self.response_channel.0.send(response) {
                debug!(
                    "Failed sending complete response for stream_id [{}]: {:?}",
                    self.stream_id, error
                );
            }
        }
    }

    mod partial_response_impl {
        use std::sync::Arc;

        use log::{debug, error};

        use crate::client_manager::persistant_stream::{StreamControlFlow, StreamEvent, StreamSub};

        use super::{CompletedResponse, Http3ResponseBody, PartialResponse, UploadProgressStatus};

        pub fn handle_down_stream(
            partial_response: &mut PartialResponse,
            body: Http3ResponseBody,
            stream_sub: &StreamSub,
        ) {
            //update partial response with incoming stream body and send to user when all specified
            //bytes length has been read.

            partial_response.stream_message_count += 1;
            match partial_response.start_new_body_reception(body.packet) {
                Some(completed_coll) => {
                    for completed in completed_coll {
                        let stream_event = StreamEvent::new(
                            partial_response.req_path.clone(),
                            partial_response.stream_id,
                            if let Some(hdrs) = partial_response.headers.clone() {
                                hdrs
                            } else {
                                vec![]
                            },
                            completed,
                        );

                        stream_sub.callback(stream_event, StreamControlFlow);
                    }
                }
                None => {}
            }
        }

        pub fn respond_once(
            partial_response: &mut PartialResponse,
            body: Http3ResponseBody,
            status: usize,
            content_len: usize,
            can_delete_in_table: &mut bool,
        ) {
            let percentage_completed = partial_response.data.len() / content_len;
            if body.packet.len() > 0 {
                partial_response.packet_count += 1;
                partial_response.data.extend_from_slice(body.packet());
            }
            for sub in &partial_response.event_subscriber {
                if let Err(e) = sub.on_download_progress(super::DownloadProgressStatus::new(
                    partial_response.req_path.as_str(),
                    partial_response.request_uuid,
                    partial_response.data.len(),
                    content_len,
                    partial_response.data.len() as f32 / content_len as f32,
                )) {
                    error!("Failed to send Upload progress")
                }
            }

            if body.is_end() {
                if let Some(total_len) = partial_response.content_length {
                    let percentage_completed =
                        partial_response.data.len() as f32 / total_len as f32;

                    for sub in &partial_response.event_subscriber {
                        if let Err(e) = sub.on_upload_progress(UploadProgressStatus::new(
                            partial_response.req_path.as_str(),
                            partial_response.request_uuid,
                            partial_response.data.len(),
                            total_len,
                            percentage_completed,
                        )) {
                            error!("Failed to send Upload progress")
                        }
                    }
                }
                if status != 100 {
                    if let Err(e) =
                        partial_response
                            .response_channel
                            .0
                            .send(CompletedResponse::new(
                                partial_response.stream_id,
                                std::mem::replace(
                                    partial_response.headers.as_mut().unwrap(),
                                    Vec::with_capacity(1),
                                ),
                                std::mem::replace(&mut partial_response.data, vec![]),
                            ))
                    {
                        debug!(
                            "Error: Failed sending complete response for stream_id [{}] -> [{:?}]",
                            body.stream_id(),
                            e
                        );
                    }
                    *can_delete_in_table = true;
                }
            }
        }
    }
}
mod response_manager_worker {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use log::{debug, info, trace, warn};
    use quiche::h3::NameValue;
    use uuid::Uuid;

    use crate::{
        client_manager::request_manager::Http3RequestBuilder, thread_controller::ThreadController,
    };

    use self::{response_builder::PartialResponse, response_mngr::PartialResponseReceiver};

    use super::*;

    ///
    ///Run the partial Response table response manager
    ///
    /// Response queue pops the responseEvent from the server, partial_response_receiver is the
    /// channel that receives the partial responses for registration.
    ///
    pub fn run(
        response_queue: ResponseQueue,
        partial_response_receiver: PartialResponseReceiver,
        thread_controller: &ThreadController,
        request_builder_table: &Arc<Mutex<HashMap<Uuid, Http3RequestBuilder>>>,
        partial_response_table: Arc<Mutex<HashMap<(u64, String), PartialResponse>>>,
        epoch: Arc<std::sync::atomic::AtomicU64>,
    ) {
        let manager_id = Uuid::new_v4();
        let partial_table_clone_0 = partial_response_table.clone();
        let partial_table_clone_1 = partial_response_table.clone();
        let response_worker_manager_id = manager_id;
        let waiter_worker_manager_id = manager_id;
        trace!(
            "[faces_diag][quic_client][response] manager_started manager_id={}",
            manager_id
        );
        std::thread::spawn(move || {
            while let Ok(server_response) = response_queue.pop_response() {
                let table_guard = &mut *partial_table_clone_0.lock().unwrap();
                let (stream_id, conn_id) = server_response.ids();
                let event_kind = match &server_response {
                    Http3Response::Header(_) => "headers",
                    Http3Response::Body(body) if body.is_end() => "finished",
                    Http3Response::Body(_) => "data",
                };
                let status = match &server_response {
                    Http3Response::Header(headers) => headers
                        .headers()
                        .iter()
                        .find(|header| header.name() == b":status")
                        .map(|header| String::from_utf8_lossy(header.value()).into_owned())
                        .unwrap_or_else(|| "missing".to_owned()),
                    Http3Response::Body(_) => "none".to_owned(),
                };
                let payload_len = server_response.len().unwrap_or(0);
                let is_end = server_response.is_end();
                let table_size = table_guard.len();
                let mut delete_entry = false;
                if let Some(entry) = table_guard.get_mut(&(stream_id, conn_id.to_owned())) {
                    trace!(
                        "[faces_diag][quic_client][response] matched manager_id={} path={} request_id={} stream_id={} conn_id={} event={} status={} payload_len={} end={} table_size={}",
                        response_worker_manager_id,
                        entry.req_path(),
                        entry.get_request_id(),
                        stream_id,
                        conn_id,
                        event_kind,
                        status,
                        payload_len,
                        is_end,
                        table_size
                    );
                    delete_entry = entry.extend_data(server_response);
                } else {
                    trace!(
                        "[faces_diag][quic_client][response] orphan manager_id={} stream_id={} conn_id={} event={} status={} payload_len={} end={} table_size={}",
                        response_worker_manager_id,
                        stream_id,
                        conn_id,
                        event_kind,
                        status,
                        payload_len,
                        is_end,
                        table_size
                    );
                }

                if delete_entry {
                    table_guard.remove(&(stream_id, conn_id.to_owned()));
                    trace!(
                        "[faces_diag][quic_client][response] completed_and_removed manager_id={} stream_id={} conn_id={} table_size={}",
                        response_worker_manager_id,
                        stream_id,
                        conn_id,
                        table_guard.len()
                    );
                }
            }
            println!("ThreadController: response queue is ending !!");
        });

        std::thread::spawn(move || {
            while let Ok(submission) = partial_response_receiver.recv() {
                let table_guard = &mut *partial_table_clone_1.lock().unwrap();
                if submission.epoch != epoch.load(std::sync::atomic::Ordering::Acquire) {
                    continue;
                }
                let partial_response_submission = submission.response;
                let stream_id = partial_response_submission.stream_id();
                let conn_id = partial_response_submission.connexion_id().to_owned();
                let request_id = partial_response_submission.get_request_id();
                let path = partial_response_submission.req_path().to_owned();
                let replaced = table_guard
                    .insert((stream_id, conn_id.clone()), partial_response_submission)
                    .is_some();
                trace!(
                    "[faces_diag][quic_client][response] waiter_registered manager_id={} path={} request_id={} stream_id={} conn_id={} replaced={} table_size={}",
                    waiter_worker_manager_id,
                    path,
                    request_id,
                    stream_id,
                    conn_id,
                    replaced,
                    table_guard.len()
                );
            }
            println!("ThreadController: partial_response receiver  is ending !!");
        });
    }
}
