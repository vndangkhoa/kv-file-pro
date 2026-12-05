use clap::Parser;
use std::path::PathBuf;

#[derive(Parser, Debug, Clone)]
#[command(name = "kv-file", author = "Khoa Vo", version, about = "kv-file — Modern Self-Hosted File Manager")]
pub struct Config {
    #[arg(short = 'H', long, env = "KV_HOST", default_value = "0.0.0.0")]
    pub host: String,

    #[arg(short, long, env = "KV_PORT", default_value_t = 8866)]
    pub port: u16,

    #[arg(long, env = "KV_DATA_DIR", default_value = "./data")]
    pub data_dir: PathBuf,

    #[arg(long, env = "KV_STORAGE_ROOTS", value_delimiter = ':', default_value = "./storage")]
    pub storage_roots: Vec<String>,

    #[arg(long, env = "KV_LICENSE_KEY")]
    pub license_key: Option<String>,

    #[arg(long, env = "KV_WATCH_ENABLED", default_value_t = true, action = clap::ArgAction::Set)]
    pub watch_enabled: bool,

    #[arg(long, env = "KV_WATCH_MAX_DIRS", default_value_t = 10_000)]
    pub watch_max_dirs: usize,

    #[arg(long, env = "KV_WATCH_MAX_DEPTH", default_value_t = 4)]
    pub watch_max_depth: usize,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct StorageRootInfo {
    pub name: String,
    pub path: PathBuf,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub used_bytes: u64,
}

impl Config {
    pub fn parse_roots(&self) -> Vec<(String, PathBuf)> {
        let mut roots = Vec::new();
        for r in &self.storage_roots {
            let (name, path) = if let Some((n, p)) = r.split_once('=') {
                (n.trim().to_string(), PathBuf::from(p.trim()))
            } else {
                let path = PathBuf::from(r);
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("storage")
                    .to_string();
                (name, path)
            };
            roots.push((name, path));
        }
        if roots.is_empty() {
            roots.push(("storage".to_string(), PathBuf::from("./storage")));
        }
        roots
    }
}
