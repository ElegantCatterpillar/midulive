//! Operaciones con archivos que `std` no ofrece.

use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "la ruta contiene un byte nulo"))
}

/// Intercambia de una vez lo que hay en `a` y en `b` (archivos o carpetas del
/// mismo volumen): ninguna de las dos rutas llega a estar vacía, ni siquiera si
/// el proceso muere a mitad.
pub fn swap(a: &Path, b: &Path) -> io::Result<()> {
    let (a, b) = (c_path(a)?, c_path(b)?);
    // SAFETY: las dos rutas son cadenas C terminadas en nulo que viven hasta
    // que vuelve la llamada, y RENAME_SWAP es una opción válida de renamex_np.
    if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Si el usuario puede escribir en `path` (crear, renombrar o borrar dentro si
/// es una carpeta).
pub fn is_writable(path: &Path) -> bool {
    let Ok(path) = c_path(path) else { return false };
    // SAFETY: `path` es una cadena C terminada en nulo que vive hasta que
    // vuelve la llamada; access sólo la lee.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swaps_folders() {
        let dir = std::env::temp_dir().join(format!("midulive-swap-{}", std::process::id()));
        let (a, b) = (dir.join("a"), dir.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("version"), "1").unwrap();
        std::fs::write(b.join("version"), "2").unwrap();
        swap(&a, &b).unwrap();
        assert_eq!(std::fs::read_to_string(a.join("version")).unwrap(), "2");
        assert_eq!(std::fs::read_to_string(b.join("version")).unwrap(), "1");
        assert!(swap(&a, &dir.join("missing")).is_err());
        assert!(is_writable(&dir));
        assert!(!is_writable(Path::new("/System")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
