//! Minted tokens on disk: `<state dir>/tokens/<key>`, the token's id on the first line and its secret on the
//! second; the folder 0700 and each file 0600, owned by matara-docker.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;

use crate::model::Secret;
use crate::ports::{Minted, Store};

pub struct Files {
    dir: PathBuf,
}

impl Files {
    pub fn open(state_dir: &std::path::Path) -> Result<Self, String> {
        let dir = state_dir.join("tokens");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| format!("cannot make {}: {e}", dir.display()))?;
        Ok(Files { dir })
    }
}

impl Store for Files {
    fn get(&self, key: &str) -> Option<Minted> {
        let s = fs::read_to_string(self.dir.join(key)).ok()?;
        let (id, secret) = s.trim().split_once('\n')?;
        (!id.is_empty() && !secret.is_empty()).then(|| Minted {
            id: id.to_owned(),
            secret: Secret::new(secret),
        })
    }

    fn put(&self, key: &str, token: &Minted) -> Result<(), String> {
        let tmp = self.dir.join(format!(".{key}.new"));
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("cannot write a token file: {e}"))?;
        f.write_all(format!("{}\n{}", token.id, token.secret.expose()).as_bytes())
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("cannot write a token file: {e}"))?;
        fs::rename(&tmp, self.dir.join(key)).map_err(|e| format!("cannot write a token file: {e}"))
    }

    fn forget(&self, key: &str) {
        let _ = fs::remove_file(self.dir.join(key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn tokens_are_kept_with_tight_modes() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("md-store-{}", uuid::Uuid::new_v4()));
        let s = Files::open(&dir).unwrap();
        let t = Minted {
            id: "tok1".into(),
            secret: Secret::new("s3cret"),
        };
        s.put("runs", &t).unwrap();
        let back = s.get("runs").unwrap();
        assert_eq!((back.id.as_str(), back.secret.expose()), ("tok1", "s3cret"));
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.join("tokens")), 0o700);
        assert_eq!(mode(&dir.join("tokens/runs")), 0o600);
        s.forget("runs");
        assert!(s.get("runs").is_none());
        fs::remove_dir_all(dir).unwrap();
    }
}
