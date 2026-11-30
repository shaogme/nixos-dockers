use crate::{
    read_message, write_message, AbstractEndpoint, ClientMessage, ClientRequest, HelloInfo,
    IdentityRequest, PreparedIdentity, ServerMessage, ServerResponse, PROTOCOL_VERSION,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::{Display, Formatter, Result as FmtResult},
    net::Shutdown,
    os::unix::net::UnixStream,
    path::Path,
    time::{Duration, Instant},
};

#[derive(Debug)]
pub struct IdentityBrokerError {
    message: String,
}

impl IdentityBrokerError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl Display for IdentityBrokerError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        formatter.write_str(&self.message)
    }
}

impl Error for IdentityBrokerError {}

#[derive(Clone, Debug)]
pub struct IdentityBrokerClient {
    endpoint: AbstractEndpoint,
    expected_peer_uid: u32,
    timeout: Duration,
}

impl IdentityBrokerClient {
    pub fn new(endpoint: AbstractEndpoint, expected_peer_uid: u32, timeout: Duration) -> Self {
        Self {
            endpoint,
            expected_peer_uid,
            timeout,
        }
    }

    pub fn hello(&self) -> Result<HelloInfo, IdentityBrokerError> {
        let mut stream = self.connect()?;
        write_message(
            &mut stream,
            &ClientMessage {
                version: PROTOCOL_VERSION,
                request: ClientRequest::Hello,
            },
        )
        .map_err(|error| {
            IdentityBrokerError::new(format!("identity broker write failed: {error}"))
        })?;
        expect_hello(&mut stream)
    }

    pub fn resolve(
        &self,
        requested: IdentityRequest,
        cwd: &Path,
        inputs: BTreeMap<String, String>,
        environment: BTreeMap<String, String>,
    ) -> Result<PreparedIdentity, IdentityBrokerError> {
        let mut stream = self.connect()?;

        write_message(
            &mut stream,
            &ClientMessage {
                version: PROTOCOL_VERSION,
                request: ClientRequest::Hello,
            },
        )
        .map_err(|error| {
            IdentityBrokerError::new(format!("identity broker write failed: {error}"))
        })?;
        let hello = expect_hello(&mut stream)?;

        let allowed_inputs = hello.runtime_inputs.into_iter().collect::<BTreeSet<_>>();
        let allowed_environment = hello.environment_names.into_iter().collect::<BTreeSet<_>>();
        let inputs = restrict_to_allowed(inputs, &allowed_inputs);
        let environment = restrict_to_allowed(environment, &allowed_environment);
        write_message(
            &mut stream,
            &ClientMessage {
                version: PROTOCOL_VERSION,
                request: ClientRequest::PrepareIdentity {
                    cwd: cwd.to_path_buf(),
                    inputs,
                    environment,
                    requested,
                },
            },
        )
        .map_err(|error| {
            IdentityBrokerError::new(format!("identity broker write failed: {error}"))
        })?;
        let response = read_message::<ServerMessage>(&mut stream).map_err(|error| {
            IdentityBrokerError::new(format!("identity broker response is invalid: {error}"))
        })?;
        let _ = stream.shutdown(Shutdown::Both);
        if response.version != PROTOCOL_VERSION {
            return Err(IdentityBrokerError::new(
                "identity broker returned an unsupported protocol version".to_owned(),
            ));
        }
        let identity = match response.response {
            ServerResponse::Identity(identity) => identity,
            ServerResponse::Error(error) => {
                return Err(IdentityBrokerError::new(format!(
                    "{}: {}",
                    error.class, error.message
                )))
            }
            ServerResponse::Hello(_)
            | ServerResponse::PreparedExec(_)
            | ServerResponse::CommitResult(_)
            | ServerResponse::Status(_)
            | ServerResponse::PlanPage(_)
            | ServerResponse::Doctor(_)
            | ServerResponse::Other => {
                return Err(IdentityBrokerError::new(
                    "identity broker returned an unexpected response".to_owned(),
                ))
            }
        };
        validate_identity(&identity)?;
        Ok(identity)
    }

    fn connect(&self) -> Result<UnixStream, IdentityBrokerError> {
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or_else(|| IdentityBrokerError::new("identity broker timeout is invalid"))?;
        let stream = self.endpoint.connect_until(deadline).map_err(|error| {
            IdentityBrokerError::new(format!("identity broker unavailable: {error}"))
        })?;
        let peer = AbstractEndpoint::peer_credentials(&stream).map_err(|error| {
            IdentityBrokerError::new(format!("identity broker peer check failed: {error}"))
        })?;
        if peer.uid != self.expected_peer_uid {
            return Err(IdentityBrokerError::new(format!(
                "identity broker peer UID {} does not match the expected UID {}",
                peer.uid, self.expected_peer_uid
            )));
        }
        stream
            .set_read_timeout(Some(self.timeout))
            .and_then(|_| stream.set_write_timeout(Some(self.timeout)))
            .map_err(|error| {
                IdentityBrokerError::new(format!("identity broker stream setup failed: {error}"))
            })?;
        Ok(stream)
    }
}

fn expect_hello(stream: &mut UnixStream) -> Result<HelloInfo, IdentityBrokerError> {
    let response = read_message::<ServerMessage>(stream).map_err(|error| {
        IdentityBrokerError::new(format!("identity broker response is invalid: {error}"))
    })?;
    if response.version != PROTOCOL_VERSION {
        return Err(IdentityBrokerError::new(
            "identity broker returned an unsupported protocol version".to_owned(),
        ));
    }
    match response.response {
        ServerResponse::Hello(hello) => Ok(hello),
        ServerResponse::Error(error) => Err(IdentityBrokerError::new(format!(
            "{}: {}",
            error.class, error.message
        ))),
        ServerResponse::Identity(_)
        | ServerResponse::PreparedExec(_)
        | ServerResponse::CommitResult(_)
        | ServerResponse::Status(_)
        | ServerResponse::PlanPage(_)
        | ServerResponse::Doctor(_)
        | ServerResponse::Other => Err(IdentityBrokerError::new(
            "identity broker hello failed".to_owned(),
        )),
    }
}

fn restrict_to_allowed(
    values: BTreeMap<String, String>,
    allowed: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    values
        .into_iter()
        .filter(|(name, _)| allowed.contains(name))
        .collect()
}

fn validate_identity(identity: &PreparedIdentity) -> Result<(), IdentityBrokerError> {
    if identity.user.is_empty()
        || identity.user.contains('\0')
        || !identity.home.is_absolute()
        || identity
            .supplemental_groups
            .windows(2)
            .any(|groups| groups[0] >= groups[1])
        || (identity.uid == 0 && identity.gid != 0)
        || (identity.run_as_root && identity.uid != 0)
    {
        return Err(IdentityBrokerError::new(
            "identity broker returned an invalid identity".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::IdentityBrokerClient;
    use crate::{
        read_message, write_message, AbstractEndpoint, BackendState, ClientMessage, ClientRequest,
        HelloInfo, IdentityRequest, PreparedIdentity, ProtocolLimits, ServerMessage,
        ServerResponse, PROTOCOL_VERSION,
    };
    use libc::geteuid;
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
        process::id,
        thread,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn identity_client_filters_runtime_values_and_decodes_the_shared_response() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let endpoint =
            AbstractEndpoint::new(format!("container-init-protocol-{}-{nonce}", id())).unwrap();
        let listener = endpoint.bind(4).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let hello: ClientMessage = read_message(&mut stream).unwrap();
            assert!(matches!(hello.request, ClientRequest::Hello));
            write_message(
                &mut stream,
                &ServerMessage {
                    version: PROTOCOL_VERSION,
                    response: ServerResponse::Hello(HelloInfo {
                        state: BackendState::Ready,
                        profile: "profile".to_owned(),
                        snapshot_id: "snapshot".to_owned(),
                        runtime_inputs: vec!["HOST_UID".to_owned()],
                        environment_names: vec!["HOME".to_owned()],
                        limits: ProtocolLimits::current(),
                    }),
                },
            )
            .unwrap();
            let prepare: ClientMessage = read_message(&mut stream).unwrap();
            match prepare.request {
                ClientRequest::PrepareIdentity {
                    inputs,
                    environment,
                    ..
                } => {
                    assert_eq!(
                        inputs,
                        BTreeMap::from([("HOST_UID".to_owned(), "1000".to_owned())])
                    );
                    assert_eq!(
                        environment,
                        BTreeMap::from([("HOME".to_owned(), "/home/dev".to_owned())])
                    );
                }
                request => panic!("unexpected request: {request:?}"),
            }
            write_message(
                &mut stream,
                &ServerMessage {
                    version: PROTOCOL_VERSION,
                    response: ServerResponse::Identity(PreparedIdentity {
                        uid: 1000,
                        gid: 1000,
                        user: "dev".to_owned(),
                        home: PathBuf::from("/home/dev"),
                        supplemental_groups: vec![1000, 1001],
                        run_as_root: false,
                    }),
                },
            )
            .unwrap();
        });

        let client =
            IdentityBrokerClient::new(endpoint, unsafe { geteuid() }, Duration::from_secs(2));
        let identity = client
            .resolve(
                IdentityRequest::Peer {
                    uid: 1000,
                    gid: 1000,
                },
                Path::new("/workspace"),
                BTreeMap::from([
                    ("HOST_UID".to_owned(), "1000".to_owned()),
                    ("SAMPLE_TOOL_AUTO_INIT".to_owned(), "1".to_owned()),
                ]),
                BTreeMap::from([
                    ("HOME".to_owned(), "/home/dev".to_owned()),
                    ("PATH".to_owned(), "/bin".to_owned()),
                ]),
            )
            .unwrap();
        server.join().unwrap();
        assert_eq!(identity.uid, 1000);
        assert_eq!(identity.user, "dev");
    }

    #[test]
    fn identity_client_rejects_an_unexpected_peer_uid_before_sending_a_frame() {
        let endpoint =
            AbstractEndpoint::new(format!("container-init-protocol-peer-{}", id())).unwrap();
        let listener = endpoint.bind(4).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            assert!(read_message::<ClientMessage>(&mut stream).is_err());
        });
        let client = IdentityBrokerClient::new(
            endpoint,
            unsafe { geteuid() }.saturating_add(1),
            Duration::from_secs(1),
        );
        let error = client.hello().unwrap_err();
        assert!(error
            .to_string()
            .contains("does not match the expected UID"));
        server.join().unwrap();
    }
}
