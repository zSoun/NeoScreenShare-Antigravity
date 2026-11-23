use serde::{Deserialize, Serialize};

/// Espelho exato de `packages/protocol/src/index.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientKind {
    Native,
    Web,
    Sfu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamKind {
    Screen,
    Window,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInfo {
    pub id: String,
    pub title: String,
    pub kind: StreamKind,
    pub audio: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<VideoCodec>,
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IceUrls {
    One(String),
    Many(Vec<String>),
}

impl IceUrls {
    pub fn as_vec(&self) -> Vec<String> {
        match self {
            IceUrls::One(s) => vec![s.clone()],
            IceUrls::Many(v) => v.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServer {
    pub urls: IceUrls,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerInfo {
    pub id: String,
    pub name: String,
    pub client: ClientKind,
    pub streams: Vec<StreamInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SignalData {
    Watch {
        stream: String,
    },
    Offer {
        stream: String,
        sdp: String,
    },
    Answer {
        stream: String,
        sdp: String,
    },
    Candidate {
        stream: String,
        candidate: String,
        #[serde(rename = "sdpMid", skip_serializing_if = "Option::is_none")]
        sdp_mid: Option<String>,
    },
    Stop {
        stream: String,
    },
    Status {
        stream: String,
        #[serde(rename = "weakConnection", skip_serializing_if = "Option::is_none")]
        weak_connection: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        paused: Option<bool>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ClientMsg {
    Hello {
        name: String,
        client: ClientKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        password: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        owner: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        member: Option<String>,
    },
    Streams {
        streams: Vec<StreamInfo>,
    },
    Signal {
        to: String,
        data: SignalData,
    },
    SetPassword {
        password: Option<String>,
    },
    Ping,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum ServerMsg {
    Welcome {
        id: String,
        peers: Vec<PeerInfo>,
        #[serde(skip_serializing_if = "Option::is_none")]
        ice: Option<Vec<IceServer>>,
        #[serde(rename = "hasPassword", skip_serializing_if = "Option::is_none")]
        has_password: Option<bool>,
        #[serde(rename = "isOwner", skip_serializing_if = "Option::is_none")]
        is_owner: Option<bool>,
    },
    Peer {
        peer: PeerInfo,
    },
    Left {
        id: String,
    },
    Signal {
        from: String,
        data: SignalData,
    },
    RoomMeta {
        #[serde(rename = "hasPassword")]
        has_password: bool,
    },
    Error {
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        fatal: Option<bool>,
    },
    Pong,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_json_matches_typescript_schema() {
        let hello = ClientMsg::Hello {
            name: "João".into(),
            client: ClientKind::Native,
            password: None,
            owner: Some("0123456789abcdef0123456789abcdef".into()),
            member: Some("aabbccdd".into()),
        };
        let raw = serde_json::to_string(&hello).unwrap();
        assert!(raw.contains(r#""t":"hello""#));
        assert!(raw.contains(r#""client":"native""#));
        assert!(raw.contains(r#""member":"aabbccdd""#));

        let welcome_json = r#"{"t":"welcome","id":"p1","peers":[],"ice":[{"urls":["stun:stun.cloudflare.com:3478"]}],"hasPassword":true,"isOwner":true}"#;
        let parsed: ServerMsg = serde_json::from_str(welcome_json).unwrap();
        match parsed {
            ServerMsg::Welcome {
                id,
                has_password,
                is_owner,
                ..
            } => {
                assert_eq!(id, "p1");
                assert_eq!(has_password, Some(true));
                assert_eq!(is_owner, Some(true));
            }
            _ => panic!("expected welcome"),
        }

        let status = ClientMsg::Signal {
            to: "v1".into(),
            data: SignalData::Status {
                stream: "main".into(),
                weak_connection: Some(true),
                paused: Some(false),
            },
        };
        let sraw = serde_json::to_string(&status).unwrap();
        assert!(sraw.contains(r#""weakConnection":true"#));
    }
}
