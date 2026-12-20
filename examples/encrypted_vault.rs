//! Creating an encrypted OIFS container (`XAES-256-GCM` + `AES-256-GCM-SIV`
//! filenames) with `OpenOptions`, closing it, and reopening in strict read-only
//! mode (`O_RDONLY`, shared OS read lock, `PROT_READ` mmap).
//!
//! Run with: `cargo run --example encrypted_vault`

use std::io::Read;

use oifs::Argon2Params;
use oifs::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::temp_dir().join(format!("oifs_example_vault_{}.img", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let password = "correct-horse-battery-staple";
    // Lightweight KDF parameters keep this example snappy; use Argon2Params::default() in production.
    let demo_kdf = Argon2Params {
        m_cost_kib: 8 * 1024,
        t_cost: 1,
        p_cost: 1,
    };

    {
        let dm = OpenOptions::new()
            .size_mb(16)
            .journal(true)
            .password(password)
            .cipher(EncryptionCipher::Aes256Gcm)
            .argon2_params(demo_kdf)
            .open(&path)?;

        dm.create_file_with_data(0, "secret.txt", b"top secret payload", CompressionMode::Auto)?;
        dm.flush()?;
    }

    // Reopen read-only with the same password.
    let ro = OpenOptions::new()
        .read_only(true)
        .password(password)
        .open(&path)?;
    assert!(ro.is_read_only());

    let id = ro.lookup(0, "secret.txt")?;
    let session = ro.begin_read();
    let handle = session.open_file(id)?;
    let mut text = String::new();
    handle.cursor().read_to_string(&mut text)?;
    assert_eq!(text, "top secret payload");

    println!("encrypted_vault ok: decrypted {text:?} from read-only vault");

    drop(session);
    drop(ro);
    let _ = std::fs::remove_file(&path);
    Ok(())
}
