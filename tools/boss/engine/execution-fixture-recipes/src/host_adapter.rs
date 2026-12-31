//! Host stub implementation shared across contract identities.

#[macro_export]
macro_rules! stub_host_adapter {
    ([$($contracts:tt)*] $ty:ty { $($body:tt)* }) => {
        $crate::stub_host_adapter!([$($contracts)*] [::boss_protocol] $ty { $($body)* });
    };
    ([$($contracts:tt)*] [$($protocol:tt)*] $ty:ty { $($body:tt)* }) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [] @host_id $($body)*);
    };

    // ── host_id (required) ──────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @host_id fn host_id $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* fn host_id $a -> $r $b] @ensure_repo $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @host_id $($rest:tt)*) => {
        ::core::compile_error!("stub_host_adapter! requires `fn host_id(&self) -> &str` as the first method");
    };

    // ── ensure_repo ─────────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @ensure_repo async fn ensure_repo $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn ensure_repo $a -> $r $b] @lease_workspace $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @ensure_repo $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn ensure_repo(&self, _origin: &str) -> ::anyhow::Result<$($contracts)*::CubeRepoHandle> { ::core::unimplemented!() }
        ] @lease_workspace $($rest)*);
    };

    // ── lease_workspace ─────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @lease_workspace async fn lease_workspace $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn lease_workspace $a -> $r $b] @release_workspace $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @lease_workspace $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn lease_workspace(&self, _repo_id: &str, _task: &str, _prefer: ::core::option::Option<&str>, _allow_dirty: bool, _exclude: &[&str]) -> ::anyhow::Result<$($contracts)*::CubeWorkspaceLease> { ::core::unimplemented!() }
        ] @release_workspace $($rest)*);
    };

    // ── release_workspace ───────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @release_workspace async fn release_workspace $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn release_workspace $a -> $r $b] @release_workspace_with_reset $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @release_workspace $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn release_workspace(&self, _lease_id: &str) -> ::anyhow::Result<()> { ::core::unimplemented!() }
        ] @release_workspace_with_reset $($rest)*);
    };

    // ── release_workspace_with_reset (trait default unless overridden) ──
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @release_workspace_with_reset async fn release_workspace_with_reset $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn release_workspace_with_reset $a -> $r $b] @probe_initial_input_alive $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @release_workspace_with_reset $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*] @probe_initial_input_alive $($rest)*);
    };

    // ── probe_initial_input_alive (trait default unless overridden) ────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @probe_initial_input_alive async fn probe_initial_input_alive $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn probe_initial_input_alive $a -> $r $b] @cleanup_initial_input $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @probe_initial_input_alive $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*] @cleanup_initial_input $($rest)*);
    };

    // ── cleanup_initial_input (trait default unless overridden) ────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @cleanup_initial_input async fn cleanup_initial_input $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn cleanup_initial_input $a -> $r $b] @heartbeat_lease $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @cleanup_initial_input $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*] @heartbeat_lease $($rest)*);
    };

    // ── heartbeat_lease ─────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @heartbeat_lease async fn heartbeat_lease $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn heartbeat_lease $a -> $r $b] @force_release_lease $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @heartbeat_lease $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn heartbeat_lease(&self, _lease_id: &str, _ttl_seconds: ::core::option::Option<u64>) -> ::anyhow::Result<()> { ::core::unimplemented!() }
        ] @force_release_lease $($rest)*);
    };

    // ── force_release_lease ─────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @force_release_lease async fn force_release_lease $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn force_release_lease $a -> $r $b] @create_change $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @force_release_lease $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn force_release_lease(&self, _lease_id: &str, _reason: ::core::option::Option<&str>) -> ::anyhow::Result<()> { ::core::unimplemented!() }
        ] @create_change $($rest)*);
    };

    // ── create_change ───────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @create_change async fn create_change $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn create_change $a -> $r $b] @goto_workspace $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @create_change $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn create_change(&self, _workspace_path: &::std::path::Path, _title: &str) -> ::anyhow::Result<$($contracts)*::CubeChangeHandle> { ::core::unimplemented!() }
        ] @goto_workspace $($rest)*);
    };

    // ── goto_workspace ──────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @goto_workspace async fn goto_workspace $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn goto_workspace $a -> $r $b] @workspace_status $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @goto_workspace $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn goto_workspace(&self, _workspace_path: &::std::path::Path, _pr: u64) -> ::anyhow::Result<()> { ::core::unimplemented!() }
        ] @workspace_status $($rest)*);
    };

    // ── workspace_status ────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @workspace_status async fn workspace_status $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn workspace_status $a -> $r $b] @list_workspaces $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @workspace_status $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn workspace_status(&self, _workspace_path: &::std::path::Path) -> ::anyhow::Result<$($contracts)*::CubeWorkspaceStatus> { ::core::unimplemented!() }
        ] @list_workspaces $($rest)*);
    };

    // ── list_workspaces ─────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @list_workspaces async fn list_workspaces $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn list_workspaces $a -> $r $b] @list_repos $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @list_workspaces $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn list_workspaces(&self) -> ::anyhow::Result<::std::vec::Vec<$($contracts)*::CubeWorkspaceStatus>> {
                ::std::result::Result::Ok(::std::vec::Vec::new())
            }
        ] @list_repos $($rest)*);
    };

    // ── list_repos ──────────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @list_repos async fn list_repos $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn list_repos $a -> $r $b] @command_repr $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @list_repos $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn list_repos(&self) -> ::anyhow::Result<::std::vec::Vec<$($contracts)*::CubeRepoSummary>> { ::core::unimplemented!() }
        ] @command_repr $($rest)*);
    };

    // ── command_repr (defaults to None) ─────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @command_repr fn command_repr $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* fn command_repr $a -> $r $b] @spawn_worker $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @command_repr $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            fn command_repr(&self, _args: &[&str]) -> ::core::option::Option<(::std::string::String, ::std::string::String)> { ::core::option::Option::None }
        ] @spawn_worker $($rest)*);
    };

    // ── spawn_worker ────────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @spawn_worker async fn spawn_worker $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn spawn_worker $a -> $r $b] @read_transcript_tail_bytes $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @spawn_worker $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*
            async fn spawn_worker(&self, _worker_id: &str, _execution: &$($protocol)*::WorkExecution, _work_item: &$($protocol)*::WorkItem, _workspace_path: &::std::path::Path, _cube_change_id: ::core::option::Option<&str>) -> ::anyhow::Result<$($contracts)*::RunOutcome> { ::core::unimplemented!() }
        ] @read_transcript_tail_bytes $($rest)*);
    };

    // ── read_transcript_tail_bytes (trait default unless overridden) ─────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @read_transcript_tail_bytes async fn read_transcript_tail_bytes $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn read_transcript_tail_bytes $a -> $r $b] @reattach_events_forward $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @read_transcript_tail_bytes $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*] @reattach_events_forward $($rest)*);
    };

    // ── reattach_events_forward (trait default unless overridden) ────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @reattach_events_forward async fn reattach_events_forward $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn reattach_events_forward $a -> $r $b] @probe_remote_worker_alive $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @reattach_events_forward $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*] @probe_remote_worker_alive $($rest)*);
    };

    // ── probe_remote_worker_alive (trait default unless overridden) ──────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @probe_remote_worker_alive async fn probe_remote_worker_alive $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn probe_remote_worker_alive $a -> $r $b] @read_worker_log_tail $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @probe_remote_worker_alive $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*] @read_worker_log_tail $($rest)*);
    };

    // ── read_worker_log_tail (trait default unless overridden) ───────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @read_worker_log_tail async fn read_worker_log_tail $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn read_worker_log_tail $a -> $r $b] @collect_structured_output $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @read_worker_log_tail $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*] @collect_structured_output $($rest)*);
    };

    // ── collect_structured_output (trait default unless overridden) ──────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @collect_structured_output async fn collect_structured_output $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn collect_structured_output $a -> $r $b] @probe_workspace_occupancy $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @collect_structured_output $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*] @probe_workspace_occupancy $($rest)*);
    };

    // ── probe_workspace_occupancy (trait default unless overridden) ──────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @probe_workspace_occupancy async fn probe_workspace_occupancy $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn probe_workspace_occupancy $a -> $r $b] @done $($rest)*);
    };
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @probe_workspace_occupancy $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)*] @done $($rest)*);
    };

    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @done async fn cleanup_execution_processes $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn cleanup_execution_processes $a -> $r $b] @done $($rest)*);
    };

    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @done async fn restore_preserved_work $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn restore_preserved_work $a -> $r $b] @done $($rest)*);
    };

    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @done async fn confirm_workspace_recovery_from $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn confirm_workspace_recovery_from $a -> $r $b] @done $($rest)*);
    };

    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @done async fn confirm_workspace_recovery $a:tt -> $r:ty $b:block $($rest:tt)*) => {
        $crate::stub_host_adapter!(@munch [$($contracts)*] [$($protocol)*] $ty [$($acc)* async fn confirm_workspace_recovery $a -> $r $b] @done $($rest)*);
    };

    // ── emit ────────────────────────────────────────────────────────────────
    (@munch [$($contracts:tt)*] [$($protocol:tt)*] $ty:ty [$($acc:tt)*] @done) => {
        #[::async_trait::async_trait]
        impl $($contracts)*::HostAdapter for $ty {
            $($acc)*
        }
    };
}
