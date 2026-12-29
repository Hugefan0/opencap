//! The latest epoch a node held or saw, or a witness gave out, in a small file: a restart never uses one twice.

use std::io;
use std::path::{Path, PathBuf};

use opentag_core::files;

pub struct EpochFile(PathBuf);

impl EpochFile {
    /// `who` is `redundancy` for a node of the pair and `witness` for its witness.
    pub fn new(dir: &Path, who: &str, pair: &str) -> EpochFile {
        EpochFile(dir.join(format!("{who}-{pair}.json")))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// 0 when there is no file, or none that can be read.
    pub fn read(&self) -> u64 {
        std::fs::read_to_string(&self.0)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|doc| doc["epoch"].as_u64())
            .unwrap_or(0)
    }

    pub fn save(&self, epoch: u64) -> io::Result<()> {
        files::replace(&self.0, format!("{{\"epoch\":{epoch}}}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_epoch_survives_a_restart_and_a_missing_file_is_zero() {
        let dir = std::env::temp_dir().join(format!("opentag-pair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = EpochFile::new(&dir, "redundancy", "plant-a");
        assert_eq!(file.read(), 0);
        file.save(12).unwrap();
        assert_eq!(EpochFile::new(&dir, "redundancy", "plant-a").read(), 12);
        assert_eq!(EpochFile::new(&dir, "witness", "plant-a").read(), 0, "the witness has a file of its own");
        std::fs::write(file.path(), "garbage").unwrap();
        assert_eq!(file.read(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
