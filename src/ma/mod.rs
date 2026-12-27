//! Music Assistant players as outputs of this PC.
//!
//! Each chosen player gets an input of its own at Music Assistant, over the
//! Sendspin protocol it uses for its players anyway, and Klinke tells it over
//! the HTTP API to play that input while there is sound.

pub mod api;
mod clock;
mod noise;
pub mod players;
pub mod source;

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{Context, Result, anyhow};

pub use noise::Identity;

const SECRET_FILE: &str = "music-assistant.key";

/// The secret all our inputs' identities come from, made on first use. With
/// another one, Music Assistant would see new devices.
pub fn secret(dir: &Path) -> Result<[u8; 32]> {
    let path = dir.join(SECRET_FILE);
    let shown = path.display();
    match std::fs::read(&path) {
        Ok(bytes) => return bytes.try_into().map_err(|_| anyhow!("{shown} is damaged; delete it to start afresh")),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot read {shown}")),
    }
    let mut secret = [0; 32];
    File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut secret)).context("cannot read /dev/urandom")?;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(&secret))
        .with_context(|| format!("cannot write {shown}"))?;
    Ok(secret)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_secret_is_made_once_and_private() {
        let dir = std::env::temp_dir().join(format!("klinke-secret-{}", std::process::id()));
        let first = secret(&dir).unwrap();
        assert_eq!(secret(&dir).unwrap(), first);
        let mode = std::fs::metadata(dir.join(SECRET_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Against a running Music Assistant:
    /// `KLINKE_MA=host KLINKE_MA_TOKEN=… KLINKE_MA_PLAYER=… cargo test live -- --ignored --nocapture`
    /// Plays quiet noise with a beep every 8 s, and prints when they were.
    #[test]
    #[ignore = "needs a Music Assistant"]
    fn live() {
        use super::source::{Source, Status};
        use crate::server::Broadcast;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        let var = |name: &str| std::env::var(name).unwrap();
        let (host, player) = (var("KLINKE_MA"), var("KLINKE_MA_PLAYER"));
        let api = api::Api::new(format!("http://{host}:8095"), var("KLINKE_MA_TOKEN"));
        println!("player: {:?}", api.players().unwrap().iter().find(|p| p.id == player).unwrap());
        let identity = Identity::derive(&[7; 32], &player).unwrap();
        let source = Source::start(format!("{host}:8927"), "Klinke: test", identity, 48000).unwrap();
        let wait = |wanted: Status| {
            let begin = Instant::now();
            while source.status() != wanted {
                assert!(begin.elapsed() < Duration::from_secs(10), "still {:?}", source.status());
                std::thread::sleep(Duration::from_millis(5));
            }
            println!("{wanted:?} after {:?}", begin.elapsed());
        };
        let begin = Instant::now();
        while matches!(source.status(), Status::Connecting(_)) && begin.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("{:?} after {:?}", source.status(), begin.elapsed());
        if source.status() == Status::Unapproved {
            api.approve_input(source.id()).unwrap();
        }
        wait(Status::Ready);

        let broadcast = Broadcast::new(1024);
        let sound = std::sync::Arc::clone(&broadcast);
        std::thread::spawn(move || {
            let begin = Instant::now();
            for n in 0..u32::MAX {
                let beep = n % 1600 >= 200 && n % 1600 < 204;
                let samples = (0..240u32).flat_map(|i| {
                    let t = f64::from((n % 1600) * 240 + i) / 48000.0;
                    let v = if beep { (20000.0 * (t * 1000.0 * std::f64::consts::TAU + 0.8).sin()) as i16 } else { (i % 5) as i16 - 2 };
                    [v, v]
                });
                let bytes: Vec<u8> = samples.flat_map(i16::to_le_bytes).collect();
                let due = begin + Duration::from_millis(5) * (n + 1);
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                if n % 1600 == 200 {
                    let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() - 0.005;
                    println!("SENT {at:.4}");
                }
                sound.publish(bytes.into());
            }
        });
        source.play(&broadcast);
        api.play_input(&player, source.id()).unwrap();
        wait(Status::Streaming);
        std::thread::sleep(Duration::from_secs(var("KLINKE_MA_SECONDS").parse().unwrap()));
        assert_eq!((source.status(), source.stops()), (Status::Streaming, 0));
        api.stop(&player).unwrap();
        wait(Status::Ready);
        assert_eq!(source.stops(), 1);
    }
}
