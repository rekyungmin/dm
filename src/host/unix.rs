use std::{
    fs, io,
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::Path,
    time::Duration,
};

use socket2::{Domain, SockAddr, Socket, Type};

use super::Route;

pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) fn fingerprint(path: &Path) -> io::Result<String> {
    let metadata = fs::metadata(path)?;
    if !metadata.file_type().is_socket() || metadata.uid() != rustix::process::getuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "not a Unix socket owned by the current user",
        ));
    }
    Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
}

pub(super) fn route(kind: &str, address: &str, path: &Path) -> io::Result<Route> {
    let path = path.canonicalize()?;
    let key = fingerprint(&path)?;
    let endpoint = path
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF-8 socket path"))?;
    Ok(Route {
        kind: kind.into(),
        address: address.into(),
        endpoint,
        fingerprint: key,
    })
}

pub(super) fn gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::NotConnected
            | io::ErrorKind::ConnectionRefused
    )
}

pub(super) fn access_denied(path: &Path) -> io::Result<bool> {
    let address = SockAddr::unix(path)?;
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.set_nonblocking(true)?;
    Ok(socket
        .connect(&address)
        .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied))
}

pub(super) fn connect(route: &Route) -> io::Result<UnixStream> {
    let path = Path::new(&route.endpoint);
    let verify = || {
        if fingerprint(path)? == route.fingerprint {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "registered socket has been replaced",
            ))
        }
    };
    verify()?;
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.connect_timeout(&SockAddr::unix(path)?, IO_TIMEOUT)?;
    verify()?;
    let stream = UnixStream::from(socket);
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(stream)
}
