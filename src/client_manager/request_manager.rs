#![allow(warnings)]
mod request_body;
pub use event_listener::{ProgressTracker, RequestEvent, RequestEventListener};
pub use queue_builder::{RequestChannel, RequestHead, RequestQueue};
pub use request_body::ContentType;
pub use request_body::RequestBody;
pub use request_builder::{
    Http3Request, Http3RequestBuilder, Http3RequestConfirm, Http3RequestPrep, PingStatus,
};
pub use request_format::{BodyType, H3Method};
mod event_listener;
pub(crate) use request_builder::HeaderRequest;
mod queue_builder {
    use std::time::{Duration, Instant};

    use log::{debug, info, warn};
    use quiche::h3::Header;

    use self::{
        request_body::RequestBody,
        request_builder::{BodyRequest, PingStatus},
    };

    use super::*;
    use crate::client_manager::uploads::Uploads;

    type Message = (Http3Request, crossbeam::channel::Sender<Instant>);
    type Channel = (crossbeam::channel::Sender<Message>, crossbeam::channel::Receiver<Message>);

    #[derive(Clone)]
    pub struct RequestChannel {
        uploads: Uploads,
        channel: Channel,
        readers: Channel,
    }

    #[derive(Clone)]
    pub struct RequestHead {
        pub(crate) uploads: Uploads,
        head: crossbeam::channel::Sender<Message>,
        readers: crossbeam::channel::Sender<Message>,
    }
    impl RequestHead {
        pub(crate) fn reserve_data(
            &self,
            parts: &mut Vec<Http3RequestPrep>,
            registration: &crate::client_manager::response_manager::ResponseRegistration,
        ) -> Result<Option<crate::client_manager::uploads::Lease>, ()> {
            let mut positions = parts.iter().enumerate().filter_map(|(i, part)| {
                matches!(part, Http3RequestPrep::Body(c) if c.is_data()).then_some(i)
            });
            let Some(i) = positions.next() else { return Ok(None); };
            if positions.next().is_some() { return Err(()); }
            let Http3RequestPrep::Body(content) = parts.remove(i) else { unreachable!() };
            let RequestBody::Data(reader) = content.take() else { unreachable!() };
            let data = reader.into_inner();
            if data.position() != 0 { return Err(()); }
            self.uploads.reserve(registration, data.into_inner()).map(Some)
        }

        pub fn send_request(
            &self,
            request: (Http3Request, crossbeam::channel::Sender<Instant>),
        ) -> Result<
            (),
            crossbeam::channel::SendError<(Http3Request, crossbeam::channel::Sender<Instant>)>,
        > {
            self.head.send(request)
        }
        /// Only file and stream readers may perform blocking IO off the owner loop.
        pub fn send_reader(&self, stream_id: u64, chunk_size: usize, body: RequestBody) {
            debug_assert!(!matches!(body, RequestBody::Data(_)));
            let body_sender = self.readers.clone();
            std::thread::spawn(move || {
                let mut body = body;
                let body_total_len = body.len();
                let mut byte_send = 0;
                let mut packet_send = 0;

                let number_of_packet = body.len() / chunk_size + {
                    if body.len() % chunk_size == 0 {
                        0
                    } else {
                        1
                    }
                };

                let mut packet_count = 0;
                let send_duration = Instant::now();
                let mut sending_duration = Duration::from_micros(13);
                let mut last_send = Instant::now();
                let mut read_buffer = &mut vec![0; chunk_size].into_boxed_slice();

                while let Ok(n) = body.read(&mut read_buffer) {
                    let now = Instant::now();

                    // std::thread::sleep(sending_duration);
                    let adjust_duration = crossbeam::channel::bounded::<Instant>(1);

                    let end = n + byte_send;
                    let data = read_buffer[..n].to_vec();

                    let body_request = Http3Request::Body(BodyRequest::new(
                        stream_id,
                        packet_count as usize,
                        data,
                        if end == body_total_len { true } else { false },
                    ));

                    if let Err(e) = body_sender.send((body_request, adjust_duration.0)) {
                        debug!("Error : failed sending body packet on stream [{stream_id}] packet send [{packet_send}]");
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(150));
                    byte_send += n;
                    packet_count += 1;
                    last_send = Instant::now();
                    if byte_send == body_total_len {
                        break;
                    }
                }
                println!(
                    "Body [{}] bytes send succesfully on stream [{stream_id}] in [{}] packets in [{:?}]",
                    byte_send, packet_count, send_duration.elapsed()
                );
            });
        }
        ///
        ///Here we split the given body if necessary : Send body in chunks. Open a thread that read the buffer in loop, sending chunk by chunk
        ///the body with the stream_id.
        ///
        ///# the bodies ending
        ///
        ///The bodies send by this fonction cant terminate a connection since it's a streaming
        ///context. is_end == always false.
        ///
        pub fn send_body_while_streaming(
            &self,
            stream_id: u64,
            chunk_size: usize,
            mut body: RequestBody,
        ) {
            let body_sender = self.readers.clone();
            std::thread::spawn(move || {
                let mut body = body;
                let body_total_len = body.len();
                let mut byte_send = 0;
                let mut packet_send = 0;

                let number_of_packet = body.len() / chunk_size + {
                    if body.len() % chunk_size == 0 {
                        0
                    } else {
                        1
                    }
                };

                let mut packet_count = 0;
                let send_duration = Instant::now();
                let mut sending_duration = Duration::from_micros(13);
                let mut last_send = Instant::now();
                let mut read_buffer = &mut vec![0; chunk_size].into_boxed_slice();

                while let Ok(n) = body.read(&mut read_buffer) {
                    let now = Instant::now();

                    // std::thread::sleep(sending_duration);
                    let adjust_duration = crossbeam::channel::bounded::<Instant>(1);

                    let end = n + byte_send;
                    let data = read_buffer[..n].to_vec();

                    let body_request = Http3Request::Body(BodyRequest::new(
                        stream_id,
                        packet_count as usize,
                        data,
                        false, //always false here (streaming context)
                    ));

                    if let Err(e) = body_sender.send((body_request, adjust_duration.0)) {
                        debug!("Error : failed sending body packet on stream [{stream_id}] packet send [{packet_send}]");
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(150));
                    byte_send += n;
                    packet_count += 1;
                    last_send = Instant::now();
                    if byte_send == body_total_len {
                        break;
                    }
                }
                debug!(
                    "Body [{}] bytes send succesfully on stream [{stream_id}] in [{}] packets in [{:?}]",
                    byte_send, packet_count, send_duration.elapsed()
                );
            });
        }
        pub fn send_ping(
            &self,
            ping_status: PingStatus,
        ) -> Result<
            (),
            crossbeam::channel::SendError<(Http3Request, crossbeam::channel::Sender<Instant>)>,
        > {
            let body_sender = self.head.clone();
            let adjust_duration = crossbeam::channel::bounded::<Instant>(1);

            body_sender.send((Http3Request::Ping(ping_status), adjust_duration.0))
        }
    }

    #[derive(Clone)]
    pub struct RequestQueue {
        pub(crate) uploads: Uploads,
        queue: crossbeam::channel::Receiver<Message>,
        readers: crossbeam::channel::Receiver<Message>,
    }

    impl RequestQueue {
        pub(crate) fn next_request(&self, allow_reader: bool) -> Option<Message> {
            self.queue.try_recv().ok().or_else(|| {
                if allow_reader { self.readers.try_recv().ok() } else { None }
            })
        }

        pub fn drain_stale(&self, reason: &str) -> usize {
            let started_at = Instant::now();
            let mut drained = self.uploads.clear();

            while let Some((request, adjust_send_timer)) = self.next_request(true) {
                drained += 1;
                let label = request.queue_label();
                let _ = adjust_send_timer.try_send(Instant::now());
                debug!(
                    "[faces_diag][quic_client][request_queue] stale_request_drained reason={} label={}",
                    reason, label
                );
            }

            if drained > 0 {
                warn!(
                    "[faces_diag][quic_client][request_queue] stale_flush reason={} drained_requests={} elapsed_ms={}",
                    reason,
                    drained,
                    started_at.elapsed().as_millis()
                );
            } else {
                info!(
                    "[faces_diag][quic_client][request_queue] stale_flush reason={} drained_requests=0 elapsed_ms={}",
                    reason,
                    started_at.elapsed().as_millis()
                );
            }

            drained
        }
    }
    impl RequestChannel {
        pub fn new() -> Self {
            Self {
                uploads: Uploads::default(),
                channel: crossbeam::channel::unbounded(),
                readers: crossbeam::channel::unbounded(),
            }
        }
        pub fn get_queue(&self) -> RequestQueue {
            RequestQueue {
                uploads: self.uploads.clone(),
                queue: self.channel.1.clone(),
                readers: self.readers.1.clone(),
            }
        }
        pub fn get_head(&self) -> RequestHead {
            RequestHead {
                uploads: self.uploads.clone(),
                head: self.channel.0.clone(),
                readers: self.readers.0.clone(),
            }
        }
    }
}

mod request_builder {
    use core::panic;
    use std::{
        fmt::{write, Debug},
        io::Read,
        net::SocketAddr,
        path::{Path, PathBuf},
        sync::Arc,
        thread::panicking,
        time::Duration,
    };

    use log::{debug, error, info, warn};
    use quiche::h3::{self, Header, NameValue};
    use ring::error;
    use uuid::Uuid;

    use crate::{
        client_manager::persistant_stream::{KeepAlive, PingEmissionControl},
        my_log,
    };

    use self::{
        event_listener::RequestEventListener, request_body::RequestBody, request_format::H3Method,
    };

    use super::*;

    ///
    ///Wait for the stream_id given by quic client when sending headers
    ///
    pub struct Http3RequestConfirm {
        response: crossbeam::channel::Receiver<(u64, String)>,
    }
    impl Http3RequestConfirm {
        ///
        ///Block the thread until Client releases back the stream_id for the current_request.
        ///
        ///ids are : stream_id(u64) and connexion id (string)
        ///
        pub fn wait_stream_ids(&self) -> Result<(u64, String), crossbeam::channel::RecvError> {
            match self.response.recv_timeout(Duration::from_secs(3)) {
                Ok(stream_ids) => Ok(stream_ids),
                Err(_) => Err(crossbeam::channel::RecvError),
            }
        }
    }
    ///
    ///Http3RequestPrep prepares the request to be processed by the request manager
    ///
    ///
    ///
    ///
    #[derive(Debug)]
    pub enum Http3RequestPrep {
        Body(Content),
        Header(HeaderRequest),
        Ping(Duration),
        BodyFromFile,
    }
    impl Http3RequestPrep {
        pub fn new(
            peer_socket_address: Option<SocketAddr>,
            req_build_uuid: Uuid,
        ) -> Http3RequestBuilder {
            Http3RequestBuilder {
                method: None,
                path: None,
                scheme: None,
                content_type: None,
                event_subscriber: vec![],
                user_agent: None,
                authority: peer_socket_address,
                custom_headers: None,
                ping_emission_control: None,
                long_connection_stream_id: None,
                uuid: req_build_uuid,
            }
        }
    }

    type StreamId = u64;

    ///
    ///Http3Request is the headers + backchannel pushed to the request queue, and will be popped by
    ///the quiche client.
    ///Backchannel will send back the given stream_id for this request.
    ///
    ///
    ///
    ///
    pub enum Http3Request {
        Body(BodyRequest),
        CloseStream { stream_id: u64 },
        Header(HeaderRequest),
        Ping(PingStatus),
        BodyFromFile,
        GoAway { stream_id: u64 },
    }

    impl Debug for Http3Request {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Body(body) => {
                    // let data_len = body.data.len();
                    write!(
                        f,
                        "req: body =  stream_id []",
                        //   data_len
                    )
                }
                Self::CloseStream { stream_id } => write!(f, " close stream [{}]", stream_id),
                Self::Header(header) => {
                    write!(f, " req = header [{:#?}]", header.headers())
                }
                Self::BodyFromFile => write!(f, "body from file []"),
                Self::Ping(ping_status) => write!(f, "Ping! "),
                Self::GoAway { stream_id } => write!(f, " GoAway stream [{}]", stream_id),
            }
        }
    }

    pub struct PingStatus {
        close_ping_emission: bool,
        headers: Vec<h3::Header>,
    }
    impl Default for PingStatus {
        fn default() -> Self {
            Self {
                close_ping_emission: false,
                headers: vec![
                    h3::Header::new(b":method", b"GET"),
                    Header::new(b":path", b"/ping"),
                    Header::new(b":authority", b"chat_client"),
                    Header::new(b":scheme", b":https"),
                ],
            }
        }
    }
    impl PingStatus {
        pub fn close_ping(mut self) -> Self {
            self.close_ping_emission = true;
            self
        }
        pub fn headers(&self) -> &[Header] {
            &self.headers
        }
    }

    #[derive(Debug)]
    pub struct Content {
        payload: RequestBody,
    }
    impl Content {
        pub(crate) fn is_data(&self) -> bool { matches!(self.payload, RequestBody::Data(_)) }
        pub fn take(self) -> RequestBody {
            self.payload
        }
        pub fn new(request_body: RequestBody) -> Self {
            Self {
                payload: request_body,
            }
        }
    }
    pub struct BodyRequest {
        packet_id: usize,
        stream_id: u64,
        payload: Vec<u8>,
        is_end: bool,
    }
    impl BodyRequest {
        pub fn new(stream_id: u64, packet_id: usize, payload: Vec<u8>, is_end: bool) -> Self {
            BodyRequest {
                packet_id,
                stream_id,
                payload,
                is_end,
            }
        }
        pub fn stream_id(&self) -> u64 {
            self.stream_id
        }
        pub fn packet_id(&self) -> usize {
            self.packet_id
        }
        pub fn get_reader<R: Read>(&mut self) -> Result<&mut R, ()> {
            Err(())
        }

        pub fn take_data(&mut self) -> Vec<u8> {
            std::mem::replace(&mut self.payload, Vec::with_capacity(1))
        }
        pub fn data(&self) -> &[u8] {
            &self.payload[..]
        }
        pub fn len(&self) -> usize {
            self.payload.len()
        }

        pub fn is_end(&self) -> bool {
            self.is_end
        }
    }

    #[derive(Debug)]
    pub struct HeaderRequest {
        headers: Vec<h3::Header>,
        stream_id_response: crossbeam::channel::Sender<(u64, String)>,
        is_end: bool,
        registration: Option<crate::client_manager::response_manager::ResponseRegistration>,
    }
    impl Clone for HeaderRequest {
        fn clone(&self) -> Self {
            Self {
                headers: self.headers.clone(),
                stream_id_response: self.stream_id_response.clone(),
                is_end: self.is_end,
                registration: self.registration.clone(),
            }
        }
    }
    impl HeaderRequest {
        /// Header Request: param 0 : true if server can close stream, false if bodies are
        /// following.
        pub fn new(
            is_end: bool,
            stream_id_response: crossbeam::channel::Sender<(u64, String)>,
        ) -> HeaderRequest {
            HeaderRequest {
                headers: vec![],
                stream_id_response,
                is_end,
                registration: None,
            }
        }
        pub(crate) fn set_registration(
            &mut self,
            registration: crate::client_manager::response_manager::ResponseRegistration,
        ) {
            self.registration = Some(registration);
        }
        pub(crate) fn registration(&self) -> Option<&crate::client_manager::response_manager::ResponseRegistration> { self.registration.as_ref() }
        pub(crate) fn can_register_response(&self, generation: u64) -> bool {
            self.registration
                .as_ref()
                .is_none_or(|registration| registration.is_pending(generation))
        }
        pub(crate) fn register_response(
            &self,
            stream_id: u64,
            connection: &str,
            generation: u64,
        ) -> Result<(), ()> {
            match &self.registration {
                Some(registration) => {
                    registration.bind(&(stream_id, connection.to_owned()), generation)
                }
                None => Ok(()),
            }
        }
        pub(crate) fn finish_open(
            &self,
            stream_id: u64,
            connection: &str,
            generation: u64,
        ) -> Result<(), ()> {
            self.register_response(stream_id, connection, generation)?;
            // The QUIC loop must never wait for the requesting thread.
            if self
                .stream_id_response
                .try_send((stream_id, connection.to_owned()))
                .is_err()
            {
                self.cancel_registration();
                return Err(());
            }
            Ok(())
        }
        pub(crate) fn cancel_registration(&self) {
            if let Some(registration) = &self.registration {
                registration.cancel();
            }
        }
        pub fn add_header(mut self, name: &str, value: &str) -> Self {
            self.headers
                .push(h3::Header::new(name.as_bytes(), value.as_bytes()));
            self
        }
        pub fn add_header_mut(&mut self, name: &str, value: &str) {
            self.headers
                .push(h3::Header::new(name.as_bytes(), value.as_bytes()));
        }
        pub fn add_header_option(mut self, header_option: Option<h3::Header>) -> Self {
            if let Some(hdr) = header_option {
                self.headers.push(hdr);
            };
            self
        }
        pub fn send_ids(
            &self,
            stream_id: u64,
            connexion_id: &str,
        ) -> Result<(), crossbeam::channel::SendError<(u64, String)>> {
            self.stream_id_response
                .send((stream_id, connexion_id.to_owned()))
        }
        pub fn headers(&self) -> &Vec<Header> {
            &self.headers
        }
        pub fn path(&self) -> Option<&str> {
            self.headers
                .iter()
                .find(|hdr| hdr.name() == b":path")
                .and_then(|hdr| std::str::from_utf8(hdr.value()).ok())
        }
        pub fn is_end(&self) -> bool {
            self.is_end
        }
    }

    impl Http3Request {
        pub fn new(peer_socket_address: Option<SocketAddr>, uuid: Uuid) -> Http3RequestBuilder {
            Http3RequestBuilder {
                method: None,
                path: None,
                scheme: None,
                content_type: None,
                event_subscriber: vec![],
                user_agent: None,
                authority: peer_socket_address,
                custom_headers: None,
                ping_emission_control: None,
                long_connection_stream_id: None,
                uuid,
            }
        }

        pub fn queue_label(&self) -> String {
            match self {
                Self::Body(body) => format!(
                    "body:stream_id={}:packet_id={}:end={}",
                    body.stream_id(),
                    body.packet_id(),
                    body.is_end()
                ),
                Self::CloseStream { stream_id } => format!("close_stream:stream_id={}", stream_id),
                Self::Header(header) => {
                    format!("header:path={}", header.path().unwrap_or("<unknown>"))
                }
                Self::BodyFromFile => "body_from_file".to_owned(),
                Self::Ping(_) => "ping".to_owned(),
                Self::GoAway { stream_id } => format!("goaway:stream_id={}", stream_id),
            }
        }
    }

    /// Request builder : call set_method, set_path, set_user_agent, and build.
    pub struct Http3RequestBuilder {
        method: Option<H3Method>,
        path: Option<String>,
        scheme: Option<String>,
        content_type: Option<String>,
        event_subscriber: Vec<Arc<dyn RequestEventListener + 'static + Send + Sync>>,
        user_agent: Option<String>,
        authority: Option<SocketAddr>,
        custom_headers: Option<Vec<(String, String)>>,
        ping_emission_control: Option<PingEmissionControl>,
        long_connection_stream_id: Option<u64>,
        uuid: Uuid,
    }

    impl Debug for Http3RequestBuilder {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                " Http3RequestBuilder = path [{:?}]   ,  uuid [{:?}]",
                self.path, self.uuid
            )
        }
    }

    impl Http3RequestBuilder {
        pub fn post_data(&mut self, path: String, data: Vec<u8>) -> &mut Self {
            self.post(path, RequestBody::new_data(data))
        }
        pub fn req_uuid(&self) -> Uuid {
            self.uuid
        }
        pub fn get_path(&self) -> Option<String> {
            if let Some(path) = self.path.as_ref() {
                Some(path.to_string())
            } else {
                None
            }
        }
        pub fn post_file(&mut self, req_path: String, file_path: impl AsRef<Path>) -> &mut Self {
            self.post(
                req_path,
                RequestBody::new_file_path(file_path.as_ref().to_path_buf()),
            )
        }
        pub fn post_stream(
            &mut self,
            req_path: String,
            stream: Box<dyn Read + Send + 'static>,
        ) -> &mut Self {
            self.post(req_path, RequestBody::new_stream(stream))
        }
        fn post(&mut self, path: String, payload: RequestBody) -> &mut Self {
            self.method = Some(H3Method::POST { payload });
            self.path = Some(path);
            self
        }
        pub fn down_stream(&mut self, path: String, payload: Vec<u8>) -> &mut Self {
            self.method = Some(H3Method::POST {
                payload: RequestBody::new_data(payload),
            });
            self.path = Some(path);
            self
        }
        pub fn get(&mut self, path: String) -> &mut Self {
            self.method = Some(H3Method::GET);
            self.path = Some(path);
            self
        }
        pub fn delete(&mut self, req_path: String, auth_token: String) -> &mut Self {
            self.method = Some(H3Method::DELETE);
            self.path = Some(req_path);
            self.set_header("Authorization".to_string(), auth_token);
            self
        }
        pub fn set_user_agent(&mut self, user_agent: String) -> &mut Self {
            self.user_agent = Some(user_agent);
            self
        }
        pub fn set_header(&mut self, name: String, value: String) -> &mut Self {
            if let None = self.custom_headers {
                self.custom_headers = Some(vec![(name, value)]);
            } else {
                self.custom_headers.as_mut().unwrap().push((name, value));
            }
            self
        }
        pub fn set_content_type(&mut self, content_type: ContentType) -> &mut Self {
            self.content_type = Some(content_type.to_string());
            self
        }
        pub fn subscribe_event(
            &mut self,
            event_listener: Arc<dyn RequestEventListener + 'static + Send + Sync>,
        ) {
            self.event_subscriber.push(event_listener.clone());
        }
        pub fn set_stream_ping_controller(&mut self, ping_controller: PingEmissionControl) {
            println!("Ping controller [set]");
            self.ping_emission_control = Some(ping_controller);
        }
        pub fn get_long_connection_stream_id(&self) -> Option<u64> {
            self.long_connection_stream_id
        }
        pub fn set_long_connection_stream_id(&mut self, stream_id: u64) {
            self.long_connection_stream_id = Some(stream_id);
        }
        pub fn get_stream_ping_controller(&self) -> Option<&PingEmissionControl> {
            self.ping_emission_control.as_ref()
        }
        pub fn build_down_stream(
            &mut self,
            keep_alive: &Option<KeepAlive>,
        ) -> Result<
            (
                Vec<Http3RequestPrep>,
                Vec<Arc<dyn RequestEventListener + 'static + Send + Sync>>,
                Option<Http3RequestConfirm>,
            ),
            (),
        > {
            if self.method.is_none() || self.path.is_none() || self.authority.is_none() {
                info!("http3 request, nothing to build !");
                return Err(());
            }

            let event_subscriber = std::mem::replace(&mut self.event_subscriber, vec![]);
            let (sender, receiver) = crossbeam::channel::bounded::<(u64, String)>(1);
            let confirmation = Some(Http3RequestConfirm { response: receiver });

            my_log::debug("building en cours");

            let http_request_prep = match self.method.take().unwrap() {
                H3Method::GET => {
                    let mut hdr_req = HeaderRequest::new(true, sender)
                        .add_header(":method", "GET")
                        .add_header(":scheme", "https")
                        .add_header(":path", self.path.as_ref().unwrap().to_string().as_str())
                        .add_header(
                            ":authority",
                            self.authority.as_ref().unwrap().to_string().as_str(),
                        )
                        /*
                        .add_header(
                            "user-agent",
                            self.user_agent.as_ref().unwrap().to_string().as_str(),
                        )*/
                        .add_header("accept", "*/*");
                    if let Some(headers) = &self.custom_headers {
                        for hdr in headers.iter() {
                            hdr_req.add_header_mut(hdr.0.as_str(), hdr.1.as_str());
                        }
                    }
                    let mut res = vec![Http3RequestPrep::Header(hdr_req)];
                    res
                }
                H3Method::POST { mut payload } => {
                    let has_payload = payload.len() != 0;
                    let mut content_type: Option<h3::Header> = None;
                    if let Some(content_type_set) = &self.content_type {
                        content_type = Some(h3::Header::new(
                            b"content-type",
                            content_type_set.as_bytes(),
                        ));
                    }

                    let mut hdr_req = HeaderRequest::new(!has_payload, sender)
                        .add_header(":method", "POST")
                        .add_header(":scheme", "https")
                        .add_header(":path", self.path.as_ref().unwrap().to_string().as_str())
                        .add_header("content-length", payload.len().to_string().as_str())
                        .add_header(
                            ":authority",
                            self.authority.as_ref().unwrap().to_string().as_str(),
                        )
                        .add_header_option(content_type)
                        /*
                        .add_header(
                            "user-agent",
                            self.user_agent.as_ref().unwrap().to_string().as_str(),
                        )*/
                        .add_header("accept", "*/*");
                    if let Some(headers) = &self.custom_headers {
                        for hdr in headers.iter() {
                            hdr_req.add_header_mut(hdr.0.as_str(), hdr.1.as_str());
                        }
                    }
                    let mut res = vec![Http3RequestPrep::Header(hdr_req)];
                    if has_payload {
                        res.push(Http3RequestPrep::Body(Content::new(payload)));
                    }
                    if let Some(ping_frequency) = keep_alive {
                        res.push(Http3RequestPrep::Ping(ping_frequency.duration()))
                    }
                    res
                }
                H3Method::DELETE => {
                    let mut hrd_req = HeaderRequest::new(true, sender)
                        .add_header(":method", "DELETE")
                        .add_header(":scheme", "https")
                        .add_header(":path", self.path.as_ref().unwrap().to_string().as_str())
                        .add_header(
                            ":authority",
                            self.authority.as_ref().unwrap().to_string().as_str(),
                        )
                        /*
                        .add_header(
                            "user-agent",
                            self.user_agent.as_ref().unwrap().to_string().as_str(),
                        )*/
                        .add_header("accept", "*/*");

                    if let Some(headers) = &self.custom_headers {
                        for hdr in headers.iter() {
                            hrd_req.add_header_mut(hdr.0.as_str(), hdr.1.as_str());
                        }
                    }
                    vec![Http3RequestPrep::Header(hrd_req)]
                }
                _ => vec![],
            };

            if !http_request_prep.is_empty() {
                Ok((http_request_prep, event_subscriber, confirmation))
            } else {
                Err(())
            }
        }
        pub fn build(
            &mut self,
        ) -> Result<
            (
                Vec<Http3RequestPrep>,
                Vec<Arc<dyn RequestEventListener + 'static + Send + Sync>>,
                Option<Http3RequestConfirm>,
            ),
            (),
        > {
            if self.method.is_none() || self.path.is_none() || self.authority.is_none() {
                info!("http3 request, nothing to build !");
                return Err(());
            }

            let event_subscriber = std::mem::replace(&mut self.event_subscriber, vec![]);
            let (sender, receiver) = crossbeam::channel::bounded::<(u64, String)>(1);
            let confirmation = Some(Http3RequestConfirm { response: receiver });

            let http_request_prep = match self.method.take().unwrap() {
                H3Method::GET => {
                    let mut hdr_req = HeaderRequest::new(true, sender)
                        .add_header(":method", "GET")
                        .add_header(":scheme", "https")
                        .add_header(":path", self.path.as_ref().unwrap().to_string().as_str())
                        .add_header(
                            ":authority",
                            self.authority.as_ref().unwrap().to_string().as_str(),
                        )
                        /*
                        .add_header(
                            "user-agent",
                            self.user_agent.as_ref().unwrap().to_string().as_str(),
                        )*/
                        .add_header("accept", "*/*");
                    if let Some(headers) = &self.custom_headers {
                        for hdr in headers.iter() {
                            hdr_req.add_header_mut(hdr.0.as_str(), hdr.1.as_str());
                        }
                    }
                    vec![Http3RequestPrep::Header(hdr_req)]
                }
                H3Method::POST { mut payload } => {
                    let has_payload = payload.len() != 0;
                    let mut content_type: Option<h3::Header> = None;
                    if let Some(content_type_set) = &self.content_type {
                        content_type = Some(h3::Header::new(
                            b"content-type",
                            content_type_set.as_bytes(),
                        ));
                    }

                    let mut hdr_req = HeaderRequest::new(!has_payload, sender)
                        .add_header(":method", "POST")
                        .add_header(":scheme", "https")
                        .add_header(":path", self.path.as_ref().unwrap().to_string().as_str())
                        .add_header("content-length", payload.len().to_string().as_str())
                        .add_header(
                            ":authority",
                            self.authority.as_ref().unwrap().to_string().as_str(),
                        )
                        .add_header_option(content_type)
                        /*
                        .add_header(
                            "user-agent",
                            self.user_agent.as_ref().unwrap().to_string().as_str(),
                        )*/
                        .add_header("accept", "*/*");
                    if let Some(headers) = &self.custom_headers {
                        for hdr in headers.iter() {
                            hdr_req.add_header_mut(hdr.0.as_str(), hdr.1.as_str());
                        }
                    }
                    let mut request = vec![Http3RequestPrep::Header(hdr_req)];
                    if has_payload {
                        request.push(Http3RequestPrep::Body(Content::new(payload)));
                    }
                    request
                }
                H3Method::DELETE => {
                    let mut hrd_req = HeaderRequest::new(true, sender)
                        .add_header(":method", "DELETE")
                        .add_header(":scheme", "https")
                        .add_header(":path", self.path.as_ref().unwrap().to_string().as_str())
                        .add_header(
                            ":authority",
                            self.authority.as_ref().unwrap().to_string().as_str(),
                        )
                        /*
                        .add_header(
                            "user-agent",
                            self.user_agent.as_ref().unwrap().to_string().as_str(),
                        )*/
                        .add_header("accept", "*/*");

                    if let Some(headers) = &self.custom_headers {
                        for hdr in headers.iter() {
                            hrd_req.add_header_mut(hdr.0.as_str(), hdr.1.as_str());
                        }
                    }
                    vec![Http3RequestPrep::Header(hrd_req)]
                }
                _ => vec![],
            };

            if !http_request_prep.is_empty() {
                Ok((http_request_prep, event_subscriber, confirmation))
            } else {
                Err(())
            }
        }
    }
}

mod request_format {

    use self::request_body::RequestBody;

    use super::*;
    use quiche::h3;
    #[derive(Debug, PartialEq)]
    pub enum H3Method {
        GET,
        POST { payload: RequestBody },
        PUT,
        DELETE,
        STREAM,
    }

    impl H3Method {
        ///
        ///Parse method name from raw bytes.
        ///
        ///
        pub fn parse(input: &[u8]) -> Result<H3Method, ()> {
            match &String::from_utf8_lossy(input)[..] {
                "GET" => Ok(H3Method::GET),
                "POST" => Ok(H3Method::POST {
                    payload: RequestBody::Empty,
                }),
                "PUT" => Ok(H3Method::PUT),
                "DELETE" => Ok(H3Method::DELETE),
                &_ => Err(()),
            }
        }
    }

    #[derive(PartialEq)]
    pub enum BodyType {
        Ping,
        Message(String),
        File(String),
        Array,
    }

    pub struct RequestForm {
        method: H3Method,
        path: &'static str,
        scheme: &'static str,
        authority: Option<&'static str>,
        body_cb: Box<
            dyn Fn(&str, Option<Vec<&str>>) -> Result<(Vec<u8>, Vec<u8>), ()>
                + Send
                + Sync
                + 'static,
        >,
        body_type: BodyType,
    }

    impl PartialEq for RequestForm {
        fn eq(&self, other: &Self) -> bool {
            self.method() == other.method()
                && self.path() == self.path()
                && self.scheme == self.scheme
                && self.authority == other.authority
                && self.body_type() == other.body_type()
        }
    }

    impl RequestForm {
        pub fn new() -> RequestFormBuilder {
            RequestFormBuilder::new()
        }
        pub fn path(&self) -> &'static str {
            self.path
        }
        pub fn method(&self) -> &H3Method {
            &self.method
        }
        pub fn body_type(&self) -> &BodyType {
            &self.body_type
        }

        pub fn build_response(
            &self,
            args: Option<Vec<&str>>,
        ) -> Result<(Vec<h3::Header>, Vec<u8>), ()> {
            if let Ok((body, content_type)) = (self.body_cb)(self.path(), args) {
                let headers = vec![
                    h3::Header::new(b":status", b"200"),
                    h3::Header::new(b"alt-svc", b"h3=\":3000\""),
                    h3::Header::new(b"content-type", &content_type),
                    h3::Header::new(b"content-lenght", body.len().to_string().as_bytes()),
                ];
                return Ok((headers, body));
            }
            //to do
            Err(())
        }
    }

    pub struct RequestFormBuilder {
        method: Option<H3Method>,
        path: Option<&'static str>,
        scheme: Option<&'static str>,
        authority: Option<&'static str>,
        body_cb: Option<
            Box<
                dyn Fn(&str, Option<Vec<&str>>) -> Result<(Vec<u8>, Vec<u8>), ()>
                    /*body, content-type*/
                    + Sync
                    + Send
                    + 'static,
            >,
        >,
        body_type: Option<BodyType>,
    }

    impl RequestFormBuilder {
        pub fn new() -> Self {
            Self {
                method: None,
                path: None,
                scheme: None,
                authority: None,
                body_cb: None,
                body_type: None,
            }
        }

        pub fn build(&mut self) -> RequestForm {
            RequestForm {
                method: self.method.take().unwrap(),
                path: self.path.take().unwrap(),
                scheme: self.scheme.take().expect("expected scheme"),
                authority: self.authority.clone(),
                body_cb: self.body_cb.take().expect("No callback cb set"),
                body_type: self.body_type.take().unwrap(),
            }
        }

        ///
        /// Set the callback for the response. It exposes in parameters 0 = the path of the request,
        /// parameters 1 = the list of args if any "/path?id=foo&name=bar&other=etc"
        ///
        ///The callback returns (body, value of content-type field as bytes)
        ///
        pub fn set_body_callback(
            &mut self,
            body_cb: impl Fn(&str, Option<Vec<&str>>) -> Result<(Vec<u8>, Vec<u8>), ()>
                + Sync
                + Send
                + 'static,
        ) -> &mut Self {
            self.body_cb = Some(Box::new(body_cb));
            self
        }
        ///
        ///Set the http method. H3Method::GET, ::POST, ::PUT, ::DELETE
        ///
        ///
        pub fn set_method(&mut self, method: H3Method) -> &mut Self {
            self.method = Some(method);
            self
        }
        ///
        /// Set the request path as "/home"
        ///
        ///
        pub fn set_path(&mut self, path: &'static str) -> &mut Self {
            self.path = Some(path);
            self
        }
        ///
        /// Set the connexion type : https here
        ///
        pub fn set_scheme(&mut self, scheme: &'static str) -> &mut Self {
            self.scheme = Some(scheme);
            self
        }
        ///
        ///set the request type, in the context of the faces app
        ///
        pub fn set_body_type(&mut self, request_type: BodyType) -> &mut Self {
            self.body_type = Some(request_type);
            self
        }
    }
}

mod test {
    use std::{net::SocketAddr, str::FromStr};

    use quiche::h3::NameValue;

    use super::*;

    fn request_builder() -> Http3RequestBuilder {
        Http3RequestPrep::new(
            Some(SocketAddr::from_str("127.0.0.1:3000").unwrap()),
            uuid::Uuid::nil(),
        )
    }

    fn assert_empty_post(request: Vec<Http3RequestPrep>) {
        assert_eq!(request.len(), 1);
        let Http3RequestPrep::Header(header) = &request[0] else {
            panic!("an empty POST must be completed by its headers");
        };
        assert!(header.is_end());
        assert!(header
            .headers()
            .iter()
            .any(|header| { header.name() == b":method" && header.value() == b"POST" }));
        assert!(header
            .headers()
            .iter()
            .any(|header| { header.name() == b"content-length" && header.value() == b"0" }));
    }

    #[test]
    fn build_accepts_empty_post() {
        let mut builder = request_builder();
        builder.post_data("/capabilities".to_owned(), Vec::new());

        let (request, _, confirmation) = builder.build().unwrap();

        assert!(confirmation.is_some());
        assert_empty_post(request);
    }

    #[test]
    fn build_downstream_accepts_empty_post() {
        let mut builder = request_builder();
        builder.post_data("/events".to_owned(), Vec::new());

        let (request, _, confirmation) = builder.build_down_stream(&None).unwrap();

        assert!(confirmation.is_some());
        assert_empty_post(request);
    }

    #[test]
    fn build_non_empty_post_keeps_body_open() {
        let mut builder = request_builder();
        builder.post_data("/payload".to_owned(), vec![1]);

        let (request, _, _) = builder.build().unwrap();

        assert_eq!(request.len(), 2);
        let Http3RequestPrep::Header(header) = &request[0] else {
            panic!("the first POST part must contain headers");
        };
        assert!(!header.is_end());
        assert!(matches!(&request[1], Http3RequestPrep::Body(_)));
    }

    #[test]
    fn build_post_request() {
        /*
                let mut new_request: Http3RequestBuilder =


                    Http3Request::new(Some(SocketAddr::from_str("127.0.0.1:3000").unwrap()));

                let data = vec![0; 5000];
                let data_len = data.len();
                let body_type = BodyType::Ping;
                let request = new_request
                    .post_data("/post", data)
                    .set_user_agent("Camille")
                    .build();

                assert!(request.is_ok());

                let request = request.unwrap();

                assert!(!request.0.is_empty());
                assert!(request.2.is_some());

                // Get method build only 1 request header
                assert!(request.0.len() == 2);

                let header_r = &request.0[0];
                let body_r = &request.0[1];
                match header_r {
                    Http3RequestPrep::Header(header) => {
                        assert!(true);
                        let hdrs = header.headers();

                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b":method" && it.value() == b"POST")
                        {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b":method" && it.value() == b"GET")
                        {
                            assert!(false)
                        } else {
                            assert!(true)
                        }
                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b":authority" && it.value() == b"127.0.0.1:3000")
                        {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b":scheme" && it.value() == b"https")
                        {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                        if let Some(found) = hdrs.iter().find(|it| {
                            it.name() == b"content-length" && it.value() == data_len.to_string().as_bytes()
                        }) {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b"user-agent" && it.value() == b"Camille")
                        {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                    }
                    Http3RequestPrep::Body(_) => {
                        assert!(false)
                    }
                    Http3RequestPrep::BodyFromFile => {}
                }
        */
    }
    #[test]
    fn build_get_request() {
        /*
                let mut new_request: Http3RequestBuilder =
                    Http3Request::new(Some(SocketAddr::from_str("127.0.0.1:3000").unwrap()));

                let request = new_request.get("/path").set_user_agent("Camille").build();

                assert!(request.is_ok());

                let request = request.unwrap();

                assert!(!request.0.is_empty());
                assert!(request.2.is_some());

                // Get method build only 1 request header
                assert!(request.0.len() == 1);

                let http_request: &Http3RequestPrep = &request.0[0];
                match http_request {
                    Http3RequestPrep::Header(header) => {
                        assert!(true);
                        let hdrs = header.headers();

                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b":method" && it.value() == b"GET")
                        {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b"method" && it.value() == b"GET")
                        {
                            assert!(false)
                        } else {
                            assert!(true)
                        }
                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b":authority" && it.value() == b"127.0.0.1:3000")
                        {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b":scheme" && it.value() == b"https")
                        {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b":scheme" && it.value() == b"https")
                        {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                        if let Some(found) = hdrs
                            .iter()
                            .find(|it| it.name() == b"user-agent" && it.value() == b"Camille")
                        {
                            assert!(true)
                        } else {
                            assert!(false)
                        }
                    }
                    Http3RequestPrep::Body(_) => {
                        assert!(false)
                    }
                    Http3RequestPrep::BodyFromFile => {}
                }
        */
    }
}
