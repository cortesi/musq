/// Compound statement handling.
mod compound;
/// Low-level statement handle wrapper.
mod handle;

pub use compound::prepare_oneshot;
pub use compound::{CompoundStatement, PreparedStatement};
pub use handle::StatementHandle;
