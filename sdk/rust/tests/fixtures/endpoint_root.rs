use std::path::{Path, PathBuf};

/// Owns an endpoint namespace allocated exclusively for one test.
pub struct EndpointRoot(PathBuf);

impl EndpointRoot {
    pub fn new(path: PathBuf) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
        }
        Self(path)
    }

    #[cfg(unix)]
    #[allow(dead_code)]
    pub fn absent(path: PathBuf) -> Self {
        assert!(
            !path.exists(),
            "test root already exists: {}",
            path.display()
        );
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(unix)]
impl Drop for EndpointRoot {
    fn drop(&mut self) {
        use std::os::unix::fs::FileTypeExt;

        let result = (|| {
            let entries = match std::fs::read_dir(self.path()) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
            };
            for entry in entries {
                let entry = entry?;
                if entry.file_type()?.is_socket()
                    || entry.path().extension().is_some_and(|ext| ext == "lease")
                {
                    return Err(std::io::Error::other(format!(
                        "endpoint was not retired: {}",
                        entry.path().display()
                    )));
                }
            }
            std::fs::remove_dir_all(self.path())
        })();
        if let Err(error) = result {
            let message = format!("private test root {}: {error}", self.path().display());
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}
