//! Encryption of a Sendspin connection: the Noise handshake
//! `KKpsk2_25519_ChaChaPoly_SHA256`, in which the server speaks first even
//! though we open the connection, and the messages after it.
//!
//! Klinke does not pair. It uses the protocol's published key for devices
//! that are not paired, and Music Assistant's owner approves each input,
//! which Klinke does for them with their token.

use anyhow::{Context, Result, anyhow, bail};
use data_encoding::BASE64URL_NOPAD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use snow::params::DHChoice;
use snow::resolvers::{CryptoResolver, DefaultResolver};
use snow::{Builder, HandshakeState, TransportState};

const PATTERN: &str = "Noise_KKpsk2_25519_ChaChaPoly_SHA256";
pub const SUITE: &str = "25519_ChaChaPoly_SHA256";
/// The longest message Noise allows.
const MAX_MESSAGE: usize = 65535;
const TAG: usize = 16;

fn sentinel_psk() -> [u8; 32] {
    Sha256::digest(b"sendspin-sentinel-psk-v1").into()
}

fn psk_id(psk: &[u8; 32]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"sendspin-psk-id-v1");
    hash.update(psk);
    BASE64URL_NOPAD.encode(&hash.finalize())
}

/// Who an input is to Music Assistant: a key pair, whose public half is the
/// input's id there.
#[derive(Clone)]
pub struct Identity {
    private: [u8; 32],
    public: [u8; 32],
}

impl Identity {
    /// The identity for one player, always the same for the same `secret`,
    /// so Music Assistant knows the input again.
    pub fn derive(secret: &[u8; 32], player: &str) -> Result<Self> {
        let mut hash = Sha256::new();
        hash.update(b"klinke-input-v1");
        hash.update(secret);
        hash.update(player.as_bytes());
        let private: [u8; 32] = hash.finalize().into();
        let mut dh = DefaultResolver.resolve_dh(&DHChoice::Curve25519).context("no Curve25519")?;
        dh.set(&private);
        let public = dh.pubkey().try_into().context("unexpected key length")?;
        Ok(Identity { private, public })
    }

    pub fn id(&self) -> String {
        BASE64URL_NOPAD.encode(&self.public)
    }
}

/// The keys of an open connection.
pub struct Keys {
    transport: TransportState,
    /// The handshake's hash, which a later handshake builds on.
    hash: Vec<u8>,
    server: [u8; 32],
}

impl Keys {
    pub fn encrypt(&mut self, plain: &[u8]) -> Result<Vec<u8>> {
        let mut out = vec![0; plain.len() + TAG];
        let n = self.transport.write_message(plain, &mut out).map_err(|e| anyhow!("cannot encrypt: {e}"))?;
        out.truncate(n);
        Ok(out)
    }

    pub fn decrypt(&mut self, message: &[u8]) -> Result<Vec<u8>> {
        let mut out = vec![0; message.len()];
        let n = self.transport.read_message(message, &mut out).map_err(|e| anyhow!("cannot decrypt: {e}"))?;
        out.truncate(n);
        Ok(out)
    }

    /// Answers a handshake the server starts on the open connection to
    /// change the keys. Returns the answer, still to be sent with the old
    /// keys, and the new ones.
    pub fn renew(&self, identity: &Identity, data: &str) -> Result<(String, Keys)> {
        respond(identity, self.server, &self.hash, data, false)
    }
}

/// Answers the server's first handshake message (`data` of
/// `noise/handshake`). `client_init` and `server_init` are the messages
/// before it, exactly as they were sent. Returns the `data` to answer with.
pub fn accept(identity: &Identity, client_init: &str, server_init: &str, data: &str) -> Result<(String, Keys)> {
    let init: Value = serde_json::from_str(server_init).context("server/init is not JSON")?;
    let server_id = init["payload"]["server_id"].as_str().context("server/init has no server_id")?;
    if init["payload"]["version"] != 1 {
        bail!("Music Assistant speaks another version of the Sendspin protocol");
    }
    let server = decode_key(server_id)?;
    let prologue = [client_init.as_bytes(), server_init.as_bytes()].concat();
    respond(identity, server, &prologue, data, true)
}

fn decode_key(text: &str) -> Result<[u8; 32]> {
    let bytes = BASE64URL_NOPAD.decode(text.as_bytes()).context("invalid key")?;
    bytes.try_into().map_err(|_| anyhow!("invalid key length"))
}

fn respond(identity: &Identity, server: [u8; 32], prologue: &[u8], data: &str, first: bool) -> Result<(String, Keys)> {
    let noise = |e: snow::Error| anyhow!("the encryption handshake failed: {e}");
    let message = BASE64URL_NOPAD.decode(data.as_bytes()).context("invalid handshake data")?;
    let mut handshake: HandshakeState = Builder::new(PATTERN.parse().map_err(noise)?)
        .local_private_key(&identity.private)
        .map_err(noise)?
        .remote_public_key(&server)
        .map_err(noise)?
        .prologue(prologue)
        .map_err(noise)?
        .build_responder()
        .map_err(noise)?;
    let mut buffer = vec![0; MAX_MESSAGE];
    let n = handshake.read_message(&message, &mut buffer).map_err(noise)?;
    let offer: Value = serde_json::from_slice(&buffer[..n]).context("invalid handshake payload")?;
    let wanted = offer["psk_id"].as_str().context("the handshake names no key")?;
    let psk = sentinel_psk();
    // We hold no other key. On the first handshake the protocol has us answer
    // with this one anyway, which tells the server so.
    if !first && wanted != psk_id(&psk) {
        bail!("Music Assistant wants to use a key this PC does not have");
    }
    handshake.set_psk(2, &psk).map_err(noise)?;
    let n = handshake.write_message(b"{}", &mut buffer).map_err(noise)?;
    let answer = BASE64URL_NOPAD.encode(&buffer[..n]);
    let hash = handshake.get_handshake_hash().to_vec();
    let transport = handshake.into_transport_mode().map_err(noise)?;
    Ok((answer, Keys { transport, hash, server }))
}

/// Our first message on a connection.
pub fn client_init(identity: &Identity) -> String {
    json!({
        "type": "client/init",
        "payload": { "client_id": identity.id(), "version": 1, "suite": SUITE },
    })
    .to_string()
}

/// The server's side of the connection, for tests.
#[cfg(test)]
pub mod server {
    use super::*;

    pub struct Handshake {
        state: HandshakeState,
    }

    pub fn offer(server: &Identity, client: &Identity, prologue: &[u8]) -> (String, Handshake) {
        let mut state = Builder::new(PATTERN.parse().unwrap())
            .local_private_key(&server.private)
            .unwrap()
            .remote_public_key(&client.public)
            .unwrap()
            .prologue(prologue)
            .unwrap()
            .psk(2, &sentinel_psk())
            .unwrap()
            .build_initiator()
            .unwrap();
        let payload = json!({ "psk_id": psk_id(&sentinel_psk()), "psk_category": "sn" }).to_string();
        let mut buffer = vec![0; MAX_MESSAGE];
        let n = state.write_message(payload.as_bytes(), &mut buffer).unwrap();
        (BASE64URL_NOPAD.encode(&buffer[..n]), Handshake { state })
    }

    impl Handshake {
        pub fn finish(mut self, answer: &str, client: &Identity) -> Keys {
            let mut buffer = vec![0; MAX_MESSAGE];
            let n = self.state.read_message(&BASE64URL_NOPAD.decode(answer.as_bytes()).unwrap(), &mut buffer).unwrap();
            assert_eq!(&buffer[..n], b"{}");
            let hash = self.state.get_handshake_hash().to_vec();
            Keys { transport: self.state.into_transport_mode().unwrap(), hash, server: client.public }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_published_key_has_the_published_id() {
        assert_eq!(psk_id(&sentinel_psk()), "GFsV9tLaSQm9HcFWpKsgYQOr7wFTvNUtkmFwuVz3zoo");
    }

    #[test]
    fn an_identity_stays_the_same_and_differs_between_players() {
        let id = |secret: u8, player: &str| Identity::derive(&[secret; 32], player).unwrap().id();
        assert_eq!(id(1, "a"), id(1, "a"));
        assert_ne!(id(1, "a"), id(1, "b"));
        assert_ne!(id(1, "a"), id(2, "a"));
        assert_eq!(id(1, "a").len(), 43);
    }

    #[test]
    fn both_sides_understand_each_other_also_with_new_keys() {
        let client = Identity::derive(&[1; 32], "player").unwrap();
        let server = Identity::derive(&[2; 32], "server").unwrap();
        let hello = client_init(&client);
        let init = json!({ "type": "server/init", "payload": { "server_id": server.id(), "version": 1 } }).to_string();
        let (offer, handshake) = server::offer(&server, &client, format!("{hello}{init}").as_bytes());
        let (answer, mut ours) = accept(&client, &hello, &init, &offer).unwrap();
        let mut theirs = handshake.finish(&answer, &client);

        let sealed = ours.encrypt(b"sound").unwrap();
        assert_eq!(theirs.decrypt(&sealed).unwrap(), b"sound");
        let sealed = theirs.encrypt(b"start").unwrap();
        assert_eq!(ours.decrypt(&sealed).unwrap(), b"start");

        let (offer, handshake) = server::offer(&server, &client, &theirs.hash);
        let (answer, mut ours) = ours.renew(&client, &offer).unwrap();
        let mut theirs = handshake.finish(&answer, &client);
        let sealed = ours.encrypt(b"more").unwrap();
        assert_eq!(theirs.decrypt(&sealed).unwrap(), b"more");
    }
}
