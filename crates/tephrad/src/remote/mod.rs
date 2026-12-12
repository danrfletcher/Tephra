//! What keeps a remote source current. PR-5's GitHub source (`add`, list and
//! the first index) is in `crate::remote_github`; this is what runs after it.

pub mod account_index;
pub mod adopt;
pub mod block_id;
pub mod clone_state;
pub mod clone_sync;
pub mod docs_edit;
pub mod docs_fix;
pub mod drive_fix;
pub mod drive_write;
pub mod evict;
pub mod fetch;
pub mod github_account;
pub mod github_fix;
pub mod pin;
pub mod poll;
pub mod promote;
pub mod reasons;
pub mod remove;
pub mod safe_path;
pub mod subfolder;
pub mod unpromote;
pub mod upload;
pub mod write_guard;
