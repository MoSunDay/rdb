//! Process fixture spawning a real `rdb` binary with `amqp_bind` + `ordered_native` layout.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::common::{free_addr, TOKEN};
use tokio::net::TcpStream;

pub const AMQP_TOKEN: &str = "amqp-secret-token-04-4";

pub struct AmqpNode {
    pub child: Child,
    pub dir: PathBuf,
    pub config_path: PathBuf,
    pub stderr_path: PathBuf,
    pub amqp: String,
}

impl AmqpNode {
    pub fn kill_now(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    pub fn respawn(&mut self) {
        self.kill_now();
        let stderr = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.stderr_path)
            .expect("reopen stderr");
        self.child = Command::new(env!("CARGO_BIN_EXE_rdb"))
            .arg("-config")
            .arg(&self.config_path)
            .env_remove("RAFT_JOIN_ADDR")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr))
            .spawn()
            .expect("respawn rdb");
    }
}

impl Drop for AmqpNode {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn spawn_amqp_node(dir: &Path, token: &str) -> AmqpNode {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).expect("mkdir");
    let resp = free_addr();
    let monitor = free_addr();
    let raft_tcp = free_addr();
    let raft_http = free_addr();
    let amqp = free_addr();
    let config_path = dir.join("rdb.yml");
    let stderr_path = dir.join("rdb.stderr");
    let yaml = format!(
        "store_path: \"{dir}\"\n\
         bind: \"{resp}\"\n\
         monitor_addr: \"{monitor}\"\n\
         raft_bind_address: \"{raft_tcp}\"\n\
         raft_http_bind_address: \"{raft_http}\"\n\
         raft_token: \"{TOKEN}\"\n\
         keyspace_layout: ordered_native\n\
         amqp_bind: \"{amqp}\"\n\
         amqp_token: \"{token}\"\n",
        dir = dir.display()
    );
    std::fs::write(&config_path, yaml).expect("write yaml");
    let stderr = std::fs::File::create(&stderr_path).expect("stderr file");
    let child = Command::new(env!("CARGO_BIN_EXE_rdb"))
        .arg("-config")
        .arg(&config_path)
        .env("RAFT_BOOTSTRAP", "true")
        .env_remove("RAFT_JOIN_ADDR")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("spawn rdb");
    AmqpNode {
        child,
        dir: dir.to_path_buf(),
        config_path,
        stderr_path,
        amqp,
    }
}

pub async fn wait_accepting(addr: &str, node: &mut AmqpNode) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if TcpStream::connect(addr).await.is_ok() {
            return;
        }
        if let Ok(Some(st)) = node.child.try_wait() {
            let log = std::fs::read_to_string(&node.stderr_path).unwrap_or_default();
            panic!("rdb exited early ({st}):\n{log}");
        }
        assert!(
            Instant::now() < deadline,
            "amqp {addr} not accepting in 20s"
        );
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

pub fn amqp_uri(addr: &str, pass: &str, vhost: &str) -> String {
    let vh = if vhost == "/" {
        "%2f".to_string()
    } else {
        vhost.to_string()
    };
    format!("amqp://guest:{pass}@{addr}/{vh}?heartbeat=2")
}
