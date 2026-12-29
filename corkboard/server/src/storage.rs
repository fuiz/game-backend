use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use actix_web::web::Bytes;
use mime::Mime;
use moka::future::Cache;
use serde::{Deserialize, Serialize};
use serde_hex::{SerHex, Strict};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MediaId(#[serde(with = "SerHex::<Strict>")] u64);

impl MediaId {
    pub fn new() -> Self {
        Self(getrandom::u64().expect("failed to generate random media id"))
    }

    fn hex(self) -> String {
        format!("{:016x}", self.0)
    }
}

#[derive(Clone)]
struct CacheEntry {
    bytes: Bytes,
    content_type: Mime,
}

pub struct Memory {
    dir: PathBuf,
    cache: Cache<MediaId, CacheEntry>,
}

impl Memory {
    pub fn new(dir: &Path, cache_max_bytes: u64) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;

        let cache = Cache::builder()
            .max_capacity(cache_max_bytes)
            .weigher(|_key: &MediaId, value: &CacheEntry| -> u32 { value.bytes.len().try_into().unwrap_or(u32::MAX) })
            .build();

        Ok(Self {
            dir: dir.to_owned(),
            cache,
        })
    }

    fn data_path(&self, id: MediaId) -> PathBuf {
        self.dir.join(id.hex())
    }

    fn mime_path(&self, id: MediaId) -> PathBuf {
        self.dir.join(format!("{}.mime", id.hex()))
    }

    pub async fn store(&self, media_id: MediaId, bytes: Bytes, content_type: Mime) -> std::io::Result<()> {
        tokio::fs::write(self.data_path(media_id), &bytes).await?;
        tokio::fs::write(self.mime_path(media_id), content_type.to_string()).await?;

        self.cache.insert(media_id, CacheEntry { bytes, content_type }).await;
        Ok(())
    }

    pub async fn retrieve(&self, media_id: MediaId) -> Option<(Bytes, Mime)> {
        // Check cache first.
        if let Some(entry) = self.cache.get(&media_id).await {
            return Some((entry.bytes, entry.content_type));
        }

        // Fall back to filesystem.
        let data = tokio::fs::read(self.data_path(media_id)).await.ok()?;
        let mime_str = tokio::fs::read_to_string(self.mime_path(media_id)).await.ok()?;
        let content_type: Mime = mime_str.parse().ok()?;
        let bytes = Bytes::from(data);

        // Populate cache for next access.
        self.cache
            .insert(
                media_id,
                CacheEntry {
                    bytes: bytes.clone(),
                    content_type: content_type.clone(),
                },
            )
            .await;

        Some((bytes, content_type))
    }

    pub async fn delete(&self, media_id: MediaId) {
        let _ = tokio::fs::remove_file(self.data_path(media_id)).await;
        let _ = tokio::fs::remove_file(self.mime_path(media_id)).await;
        self.cache.invalidate(&media_id).await;
    }

    /// Removes stored files last written more than `age` ago.
    ///
    /// Each upload is deleted by a timer, which a restart loses along with the
    /// only record of the id. Goes by the names this server gives its files, as
    /// the directory may hold others.
    pub async fn sweep(&self, age: Duration) -> std::io::Result<()> {
        let mut files = tokio::fs::read_dir(&self.dir).await?;
        while let Some(file) = files.next_entry().await? {
            let name = file.file_name();
            let is_stored = name.to_str().is_some_and(|name| {
                let id = name.strip_suffix(".mime").unwrap_or(name);
                id.len() == 16 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
            });
            let is_old = || async {
                let written = file.metadata().await.ok()?.modified().ok()?;
                Some(written.elapsed().ok()? >= age)
            };
            if is_stored && is_old().await.unwrap_or(false) {
                let _ = tokio::fs::remove_file(file.path()).await;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[actix_web::test]
    async fn files_from_before_a_restart_are_swept_away() {
        let dir = std::env::temp_dir().join(format!("corkboard-test-{}", MediaId::new().hex()));
        let before = Memory::new(&dir, 1024).unwrap();
        let id = MediaId::new();
        before
            .store(id, Bytes::from_static(b"picture"), mime::IMAGE_PNG)
            .await
            .unwrap();
        std::fs::write(dir.join("notes.txt"), "keep").unwrap();

        let after = Memory::new(&dir, 1024).unwrap();
        after.sweep(Duration::from_hours(1)).await.unwrap();
        assert!(after.retrieve(id).await.is_some(), "still within its hour");

        let after = Memory::new(&dir, 1024).unwrap();
        after.sweep(Duration::ZERO).await.unwrap();
        assert!(after.retrieve(id).await.is_none());
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|file| file.unwrap().file_name())
            .collect();
        assert_eq!(left, ["notes.txt"]);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
