use std::fmt;
use std::io;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// The drive itself reported a problem.
    Io(io::Error),
    /// The data on the drive contradicts itself.
    Corrupt(String),
    /// Valid, but not something this program can handle.
    Unsupported(String),
    /// Only readable with a password.
    Encrypted,
    WrongPassword,
    /// A Mac has started to encrypt or decrypt the volume and has to finish that first.
    HalfEncrypted,
    /// The contents are in iCloud, the drive only holds a placeholder.
    OnlyInCloud,
    NotFound,
    /// A folder on the way to the item does not exist.
    PathNotFound,
    Exists,
    NotEmpty,
    NoSpace,
    /// The volume was opened without write access.
    ReadOnly,
    /// Writing to this particular item is refused.
    Denied(&'static str),
    InvalidName,
    NameTooLong,
    NotADirectory,
    IsADirectory,
}

impl Error {
    pub fn corrupt(msg: impl Into<String>) -> Self {
        Error::Corrupt(msg.into())
    }

    /// For everybody who relies on something that never got to the disk.
    pub(crate) fn unsaved() -> Self {
        Error::Io(io::Error::other("earlier changes could not be saved"))
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        // Some disks are only images, and those have more to say than a disk.
        e.downcast().unwrap_or_else(Error::Io)
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        if let Error::Io(e) = e { e } else { io::Error::other(e) }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "drive error: {e}"),
            Error::Corrupt(m) => write!(f, "the volume is damaged: {m}"),
            Error::Unsupported(m) => write!(f, "not supported: {m}"),
            Error::Encrypted => write!(f, "encrypted"),
            Error::WrongPassword => write!(f, "wrong password"),
            Error::HalfEncrypted => write!(f, "the encryption is still being changed"),
            Error::OnlyInCloud => write!(f, "the contents are only in iCloud"),
            Error::NotFound => write!(f, "not found"),
            Error::PathNotFound => write!(f, "folder not found"),
            Error::Exists => write!(f, "already exists"),
            Error::NotEmpty => write!(f, "the folder is not empty"),
            Error::NoSpace => write!(f, "not enough free space"),
            Error::ReadOnly => write!(f, "the volume is read-only"),
            Error::Denied(m) => write!(f, "refused: {m}"),
            Error::InvalidName => write!(f, "invalid name"),
            Error::NameTooLong => write!(f, "the name is too long"),
            Error::NotADirectory => write!(f, "not a folder"),
            Error::IsADirectory => write!(f, "is a folder"),
        }
    }
}

impl std::error::Error for Error {}
