/// Errors returned by the compression and decompression entry points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The output buffer passed to a slice API is too small.
    BufferTooSmall,
    /// The input ends before the stream does.
    UnexpectedEof,
    /// The stream or a meta-block header is malformed, or a padding bit
    /// isn't zero.
    InvalidHeader,
    /// A prefix code or context map description is malformed.
    InvalidPrefixCode,
    /// A meta-block's commands are malformed: a distance before the start
    /// of the output, an invalid dictionary reference, or more output than
    /// the meta-block's length.
    InvalidData,
    /// The input continues after the end of the stream.
    TrailingData,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::BufferTooSmall => "destination buffer is too small",
            Self::UnexpectedEof => "unexpected end of compressed input",
            Self::InvalidHeader => "invalid brotli header",
            Self::InvalidPrefixCode => "invalid brotli prefix code",
            Self::InvalidData => "invalid brotli meta-block data",
            Self::TrailingData => "trailing data after compressed stream",
        })
    }
}

impl core::error::Error for Error {}
