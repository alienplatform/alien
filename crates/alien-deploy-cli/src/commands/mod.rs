mod cluster_check;
pub mod down;
pub mod inputs;
pub mod join;
pub mod list;
pub mod operator;
pub mod operator_store;
pub mod register;
pub mod status;
pub mod up;
pub mod verify;
pub mod verify_helm;
pub mod verify_terraform;

pub use down::{down_command, DownArgs};
pub use inputs::{inputs_command, InputsArgs};
pub use join::{join_command, leave_command, JoinArgs, LeaveArgs};
pub use list::{list_command, ListArgs};
pub use operator::{operator_command, OperatorArgs};
pub use register::{register_command, RegisterArgs};
pub use status::{status_command, StatusArgs};
pub use up::{
    push_deletion, push_deletion_with, push_initial_setup, up_command, SetupRunOutcome, UpArgs,
};
pub use verify::{verify_command, VerifyArgs};
pub mod helm_release;
pub mod sync;
mod sync_registry;
