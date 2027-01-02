pub mod engine;
pub mod error;
pub mod net;
pub mod qr;
pub mod remote;
pub mod storage;
pub mod transfer;

pub use engine::{
    NodeConfig, PairWindowTicket, PairedDevice, PortalNode, QrPairingTicket,
};
pub use transfer::session::NodeEvent;
pub use transfer::{BatchSendResult, FileSendOutcome, SendItem, SendSource};
pub use error::CoreError;
pub use qr::QrPayload;
pub use remote::{NoopRemoteExecutor, RemoteControlContext, RemoteInputExecutor};
pub use storage::{
    align_to_cluster, compute_watermark, CleanupReport, FileOpenSpec, FileSink, FinalizedFile,
    LocalFsReceiveStorage, RealSpaceProvider, ReceiveStorage, ResumeState, SpaceProvider,
    SpaceReject, SpaceRequest, SpaceReservation, StorageError, VolumeSpaceInfo, VolumeSpaceLedger,
};
