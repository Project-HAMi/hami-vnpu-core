use std::ffi::CString;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::ptr;

use libc::{
    EEXIST, MAP_FAILED, MAP_SHARED, O_CREAT, O_EXCL, O_RDWR, PROT_READ, PROT_WRITE, c_uint, close,
    fstat, ftruncate, mmap, off_t, open,
};

use std::sync::atomic::{AtomicU64, Ordering};

use crate::shmem::{GlobalRegistry, LocalContainerShmem, MAX_MANAGERS};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Publish the local file only after sizing it. A crashed creator can leave a
/// temporary sibling, but no process can see a half-created final mapping.
pub fn open_or_create_local(path: &str) -> io::Result<&'static LocalContainerShmem> {
    match open_local(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        result => return result,
    }
    if let Some(parent) = Path::new(path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let (temp, file) = loop {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temp = format!("{path}.tmp.{}.{sequence}", std::process::id());
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o666)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = file
        .set_len(mem::size_of::<LocalContainerShmem>() as u64)
        .and_then(|()| std::fs::hard_link(&temp, path));
    let _ = std::fs::remove_file(temp);
    match result {
        Ok(()) => map_local(&file, path),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => open_local(path),
        Err(error) => Err(error),
    }
}

pub fn open_local(path: &str) -> io::Result<&'static LocalContainerShmem> {
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    map_local(&file, path)
}

fn map_local(file: &File, path: &str) -> io::Result<&'static LocalContainerShmem> {
    let size = mem::size_of::<LocalContainerShmem>();
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != size as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "incompatible local shared memory {path}: expected a regular file of {size} bytes, found {} bytes",
                metadata.len()
            ),
        ));
    }
    let ptr = unsafe {
        mmap(
            ptr::null_mut(),
            size,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if ptr == MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    // The mapped type contains only atomics. The mapping remains valid for the
    // process lifetime, provided no external user truncates the backing file.
    Ok(unsafe { &*ptr.cast::<LocalContainerShmem>() })
}

/// Open or atomically create the host-wide registry and map its complete layout.
///
/// The creator sizes and initializes a same-directory temporary file before publishing
/// it with a hard link; concurrent openers never observe a partial final path.
pub fn open_global_registry(path: &str) -> &'static GlobalRegistry {
    if let Some(parent) = Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).unwrap_or_else(|e| {
            panic!(
                "cannot create global registry directory {}: {e}",
                parent.display()
            )
        });
    }

    let size = std::mem::size_of::<GlobalRegistry>();

    let c_path = CString::new(path).unwrap();
    loop {
        let existing_fd = unsafe { open(c_path.as_ptr(), O_RDWR) };
        if existing_fd >= 0 {
            return map_existing_registry(existing_fd, size, path);
        }
        if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT) {
            panic!(
                "cannot open global registry {}: {}",
                path,
                std::io::Error::last_os_error()
            );
        }

        // Never publish the final pathname until the file has its complete size and
        // initialized header. If this process crashes, only the temporary pathname is
        // left behind and a later creator can safely retry.
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temp_path = format!("{}.tmp.{}.{}", path, std::process::id(), sequence,);
        let c_temp_path = CString::new(temp_path.as_str()).unwrap();
        let temp_fd = unsafe {
            open(
                c_temp_path.as_ptr(),
                O_RDWR | O_CREAT | O_EXCL,
                0o666 as c_uint,
            )
        };
        if temp_fd < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(EEXIST) {
                continue;
            }
            panic!(
                "cannot create temporary global registry {}: {}",
                temp_path,
                std::io::Error::last_os_error()
            );
        }

        if unsafe { ftruncate(temp_fd, size as off_t) } < 0 {
            unsafe {
                close(temp_fd);
                libc::unlink(c_temp_path.as_ptr());
            }
            panic!(
                "failed to size global registry {}: {}",
                path,
                std::io::Error::last_os_error()
            );
        }

        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                size,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                temp_fd,
                0,
            )
        };
        if ptr == MAP_FAILED {
            unsafe {
                close(temp_fd);
                libc::unlink(c_temp_path.as_ptr());
            }
            panic!(
                "mmap failed for global registry {}: {}",
                path,
                std::io::Error::last_os_error()
            );
        }

        let reg = unsafe { &*(ptr as *const GlobalRegistry) };
        reg.lock_owner.store(MAX_MANAGERS as u32, Ordering::Release);
        if unsafe { libc::msync(ptr, size, libc::MS_SYNC) } < 0 {
            unsafe {
                libc::munmap(ptr, size);
                close(temp_fd);
                libc::unlink(c_temp_path.as_ptr());
            }
            panic!(
                "failed to publish global registry {}: {}",
                path,
                std::io::Error::last_os_error()
            );
        }

        // Containers with different UIDs share this registry. open(0666) alone
        // still applies the creator's umask, so set access before publishing it.
        if unsafe { libc::fchmod(temp_fd, 0o666) } < 0 {
            let error = std::io::Error::last_os_error();
            unsafe {
                libc::munmap(ptr, size);
                close(temp_fd);
                libc::unlink(c_temp_path.as_ptr());
            }
            panic!(
                "failed to set global registry permissions {}: {error}",
                path
            );
        }

        let linked = unsafe { libc::link(c_temp_path.as_ptr(), c_path.as_ptr()) } == 0;
        let link_error = if linked {
            None
        } else {
            Some(std::io::Error::last_os_error())
        };
        unsafe {
            libc::unlink(c_temp_path.as_ptr());
            close(temp_fd);
        }
        if linked {
            return reg;
        }

        unsafe {
            libc::munmap(ptr, size);
        }
        if link_error.as_ref().and_then(std::io::Error::raw_os_error) == Some(EEXIST) {
            // Another creator won the publish race. Open its complete file on the
            // next iteration and discard this fully initialized temporary mapping.
            continue;
        }
        panic!(
            "cannot publish global registry {}: {}",
            path,
            link_error.unwrap()
        );
    }
}

fn map_existing_registry(fd: libc::c_int, size: usize, path: &str) -> &'static GlobalRegistry {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        let sized = unsafe { fstat(fd, &mut stat) == 0 && stat.st_size as usize >= size };
        if sized {
            break;
        }
        if std::time::Instant::now() >= deadline {
            unsafe {
                close(fd);
            }
            panic!("timed out waiting for global registry {} to be sized", path);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let ptr = unsafe {
        mmap(
            std::ptr::null_mut(),
            size,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd,
            0,
        )
    };
    unsafe {
        close(fd);
    }
    if ptr == MAP_FAILED {
        panic!(
            "mmap failed for global registry {}: {}",
            path,
            std::io::Error::last_os_error()
        );
    }
    unsafe { &*(ptr as *const GlobalRegistry) }
}
