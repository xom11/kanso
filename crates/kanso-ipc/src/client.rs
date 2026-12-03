use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use crate::protocol::{
    decode_line, encode_line, read_bounded_line, Event, Request, Response, MAX_MESSAGE_BYTES,
};
use crate::socket::{default_socket_path, IpcError};

/// Synchronous Unix-domain-socket IPC client for Kanso.
#[derive(Debug)]
pub struct IpcClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl IpcClient {
    /// Connect to a Kanso IPC socket at `path`.
    pub fn connect(path: impl AsRef<Path>) -> Result<Self, IpcError> {
        let socket_path = path.as_ref();
        let writer = UnixStream::connect(socket_path).map_err(|source| IpcError::Connect {
            path: socket_path.to_path_buf(),
            source,
        })?;
        let reader_stream = writer.try_clone()?;
        Ok(Self {
            reader: BufReader::new(reader_stream),
            writer,
        })
    }

    /// Connect using [`default_socket_path`].
    pub fn connect_default() -> Result<Self, IpcError> {
        Self::connect(default_socket_path())
    }

    /// Configure socket read timeout.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), IpcError> {
        self.writer.set_read_timeout(timeout)?;
        Ok(())
    }

    /// Configure socket write timeout.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> Result<(), IpcError> {
        self.writer.set_write_timeout(timeout)?;
        Ok(())
    }

    /// Send a single IPC request and read the corresponding [`Response`].
    pub fn send(&mut self, request: &Request) -> Result<Response, IpcError> {
        let frame = encode_line(request)?;
        self.writer.write_all(frame.as_bytes())?;
        self.writer.flush()?;

        let line = read_bounded_line(&mut self.reader, MAX_MESSAGE_BYTES)?
            .ok_or(IpcError::Disconnected)?;
        Ok(decode_line(&line)?)
    }

    /// Switch this connection into live event streaming mode via `Request::Subscribe`.
    pub fn subscribe(mut self) -> Result<EventStream, IpcError> {
        match self.send(&Request::Subscribe)? {
            Response::Ok => Ok(EventStream {
                reader: self.reader,
            }),
            Response::Error { message } => Err(IpcError::ServerError(message)),
            other => Err(IpcError::UnexpectedResponse(format!("{other:?}"))),
        }
    }
}

/// Streaming reader yielding [`Event`] items emitted by Kanso.
#[derive(Debug)]
pub struct EventStream {
    reader: BufReader<UnixStream>,
}

impl EventStream {
    /// Read the next event, or `Ok(None)` when the compositor closes the stream.
    pub fn next_event(&mut self) -> Result<Option<Event>, IpcError> {
        match read_bounded_line(&mut self.reader, MAX_MESSAGE_BYTES)? {
            Some(line) => Ok(Some(decode_line(&line)?)),
            None => Ok(None),
        }
    }
}

impl Iterator for EventStream {
    type Item = Result<Event, IpcError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_event() {
            Ok(Some(event)) => Some(Ok(event)),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        }
    }
}

/// Connect to `path`, send one request, and return its response.
pub fn send_once(path: impl AsRef<Path>, request: &Request) -> Result<Response, IpcError> {
    let mut client = IpcClient::connect(path)?;
    client.send(request)
}
