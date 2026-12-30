// @generated automatically by Diesel CLI.

diesel::table! {
    audit_events (id) {
        id -> Uuid,
        occurred_at -> Timestamptz,
        category -> Text,
        event_type -> Text,
        actor_kind -> Text,
        actor_user_id -> Nullable<Uuid>,
        owner_user_id -> Nullable<Uuid>,
        session_id -> Nullable<Uuid>,
        launcher_id -> Nullable<Uuid>,
        target_kind -> Text,
        target_id -> Nullable<Uuid>,
        operation_id -> Nullable<Uuid>,
        outcome -> Text,
        details -> Jsonb,
        schema_version -> Int4,
    }
}

diesel::table! {
    claude_result_cost_ledger (session_id, result_uuid) {
        session_id -> Uuid,
        result_uuid -> Text,
    }
}

diesel::table! {
    custom_subdomains (label) {
        label -> Text,
        session_id -> Uuid,
        created_by -> Nullable<Uuid>,
        created_at -> Timestamp,
    }
}

diesel::table! {
    deleted_session_costs (id) {
        id -> Uuid,
        user_id -> Uuid,
        cost_usd -> Float8,
        session_count -> Int4,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
        input_tokens -> Int8,
        output_tokens -> Int8,
        cache_creation_tokens -> Int8,
        cache_read_tokens -> Int8,
    }
}

diesel::table! {
    federation_policy (singleton) {
        singleton -> Bool,
        policy -> Jsonb,
    }
}

diesel::table! {
    forward_subdomains (label) {
        label -> Text,
        session_id -> Uuid,
        created_at -> Timestamp,
    }
}

diesel::table! {
    launcher_daemon_epochs (user_id, launcher_id) {
        user_id -> Uuid,
        launcher_id -> Uuid,
        epoch -> Uuid,
    }
}

diesel::table! {
    launcher_launch_receipts (id) {
        id -> Uuid,
        user_id -> Uuid,
        launcher_id -> Uuid,
        daemon_epoch -> Uuid,
        request_hash -> Bytea,
        succeeded -> Nullable<Bool>,
        session_id -> Nullable<Uuid>,
        finished_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    linked_client_enrollments (device_code_hash) {
        #[max_length = 64]
        device_code_hash -> Varchar,
        #[max_length = 32]
        user_code -> Varchar,
        #[max_length = 255]
        client_origin -> Varchar,
        #[max_length = 16]
        requested_scope -> Varchar,
        #[max_length = 128]
        device_label -> Nullable<Varchar>,
        created_at -> Timestamp,
        expires_at -> Timestamp,
        #[max_length = 16]
        status -> Varchar,
        user_id -> Nullable<Uuid>,
        #[max_length = 32]
        denial_reason -> Nullable<Varchar>,
    }
}

diesel::table! {
    linked_client_grants (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 255]
        client_origin -> Varchar,
        #[max_length = 16]
        scope -> Varchar,
        #[max_length = 128]
        device_label -> Nullable<Varchar>,
        created_at -> Timestamp,
        expires_at -> Timestamp,
        revoked_at -> Nullable<Timestamp>,
    }
}

diesel::table! {
    linked_ws_tickets (ticket_hash) {
        #[max_length = 64]
        ticket_hash -> Varchar,
        token_id -> Uuid,
        grant_id -> Uuid,
        user_id -> Uuid,
        #[max_length = 255]
        client_origin -> Varchar,
        #[max_length = 16]
        scope -> Varchar,
        expires_at -> Timestamp,
    }
}

diesel::table! {
    managed_permission_decisions (checkpoint_id) {
        checkpoint_id -> Uuid,
        session_id -> Uuid,
        #[max_length = 255]
        request_id -> Varchar,
        proxy_generation -> Uuid,
        actor_id -> Uuid,
        decision -> Text,
        decided_at -> Timestamptz,
    }
}

diesel::table! {
    messages (id) {
        id -> Uuid,
        session_id -> Uuid,
        #[max_length = 50]
        role -> Varchar,
        content -> Text,
        created_at -> Timestamp,
        user_id -> Uuid,
        #[max_length = 16]
        agent_type -> Varchar,
        #[max_length = 32]
        provenance_kind -> Nullable<Varchar>,
        provenance_session_id -> Nullable<Uuid>,
        #[max_length = 16]
        provenance_agent_type -> Nullable<Varchar>,
        source_created_at -> Nullable<Timestamp>,
    }
}

diesel::table! {
    pebble_deliveries (webhook_id, delivery_id) {
        webhook_id -> Uuid,
        delivery_id -> Text,
        target_session_id -> Nullable<Uuid>,
        recorded_at -> Int8,
        attempt -> Nullable<Uuid>,
        claimed_at -> Timestamptz,
        finished_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    pebble_webhooks (id) {
        id -> Uuid,
        user_id -> Uuid,
        enabled -> Bool,
        target_session_id -> Nullable<Uuid>,
        signing_nonce -> Nullable<Uuid>,
        last_test_at -> Nullable<Timestamptz>,
        last_delivery_at -> Nullable<Timestamptz>,
        last_error -> Nullable<Text>,
    }
}

diesel::table! {
    pending_inputs (id) {
        id -> Uuid,
        session_id -> Uuid,
        seq_num -> Int8,
        content -> Text,
        created_at -> Timestamp,
        #[max_length = 32]
        send_mode -> Varchar,
        client_msg_id -> Nullable<Uuid>,
        #[max_length = 32]
        reasoning_effort -> Nullable<Varchar>,
    }
}

diesel::table! {
    pending_permission_requests (id) {
        id -> Uuid,
        session_id -> Uuid,
        #[max_length = 255]
        request_id -> Varchar,
        #[max_length = 255]
        tool_name -> Varchar,
        input -> Jsonb,
        permission_suggestions -> Nullable<Jsonb>,
        created_at -> Timestamp,
        proxy_generation -> Nullable<Uuid>,
        fresh_human_required -> Bool,
    }
}

diesel::table! {
    portal_connections (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 255]
        portal_origin -> Varchar,
        instance_id -> Uuid,
        remote_user_id -> Uuid,
        #[max_length = 255]
        remote_email -> Varchar,
        #[max_length = 64]
        label -> Varchar,
        #[max_length = 16]
        scope -> Varchar,
        created_at -> Timestamp,
        updated_at -> Timestamp,
    }
}

diesel::table! {
    portal_instance (singleton) {
        singleton -> Bool,
        instance_id -> Uuid,
        created_at -> Timestamp,
    }
}

diesel::table! {
    proxy_auth_tokens (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 255]
        name -> Varchar,
        #[max_length = 64]
        token_hash -> Varchar,
        created_at -> Timestamp,
        last_used_at -> Nullable<Timestamp>,
        expires_at -> Nullable<Timestamp>,
        revoked -> Bool,
        session_id -> Nullable<Uuid>,
        #[max_length = 16]
        scope -> Nullable<Varchar>,
        linked_grant_id -> Nullable<Uuid>,
    }
}

diesel::table! {
    push_subscriptions (id) {
        id -> Uuid,
        user_id -> Uuid,
        platform -> Varchar,
        endpoint_or_token -> Text,
        p256dh -> Nullable<Text>,
        auth -> Nullable<Text>,
        device_label -> Nullable<Varchar>,
        created_at -> Timestamptz,
        last_success_at -> Nullable<Timestamptz>,
        disabled_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    schedule_access_requests (id) {
        id -> Uuid,
        session_id -> Uuid,
        can_edit -> Bool,
        expires_at -> Timestamp,
        approved -> Nullable<Bool>,
    }
}

diesel::table! {
    schedule_session_grants (task_id, session_id) {
        task_id -> Uuid,
        session_id -> Uuid,
        can_edit -> Bool,
    }
}

diesel::table! {
    scheduled_input_receipts (id) {
        id -> Uuid,
        run_id -> Uuid,
        user_id -> Uuid,
        launcher_id -> Uuid,
        session_id -> Uuid,
        input_seq -> Int8,
    }
}

diesel::table! {
    scheduled_task_runs (id) {
        id -> Uuid,
        task_id -> Uuid,
        user_id -> Uuid,
        session_id -> Uuid,
        started_at -> Timestamp,
        ended_at -> Nullable<Timestamp>,
        duration_secs -> Nullable<Int8>,
        exit_code -> Nullable<Int4>,
        #[max_length = 32]
        outcome -> Nullable<Varchar>,
        turns -> Nullable<Int4>,
        last_turn_at -> Nullable<Timestamp>,
        #[max_length = 64]
        stop_reason -> Nullable<Varchar>,
        report_required -> Bool,
        reported_success -> Nullable<Bool>,
        report_summary -> Nullable<Text>,
    }
}

diesel::table! {
    scheduled_tasks (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 255]
        name -> Varchar,
        #[max_length = 128]
        cron_expression -> Varchar,
        #[max_length = 64]
        timezone -> Varchar,
        #[max_length = 255]
        hostname -> Varchar,
        working_directory -> Text,
        prompt -> Text,
        claude_args -> Jsonb,
        #[max_length = 16]
        agent_type -> Varchar,
        enabled -> Bool,
        max_runtime_minutes -> Int4,
        last_session_id -> Nullable<Uuid>,
        last_run_at -> Nullable<Timestamp>,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        #[max_length = 16]
        session_mode -> Varchar,
        #[max_length = 16]
        worktree_mode -> Varchar,
        #[max_length = 255]
        worktree_branch -> Nullable<Varchar>,
        #[max_length = 255]
        session_name -> Nullable<Varchar>,
    }
}

diesel::table! {
    secret_access_request_groups (request_id) {
        request_id -> Uuid,
        group_id -> Uuid,
        group_size -> Int4,
        position -> Int4,
    }
}

diesel::table! {
    secret_access_requests (id) {
        id -> Uuid,
        owner_user_id -> Uuid,
        session_id -> Uuid,
        launcher_id -> Uuid,
        proxy_token_id -> Uuid,
        secret_id -> Uuid,
        version_id -> Uuid,
        generation -> Int8,
        reference -> Text,
        requested_version -> Nullable<Int4>,
        env_name -> Text,
        lifetime_seconds -> Int4,
        state -> Text,
        binding_id -> Nullable<Uuid>,
        notice_message_id -> Nullable<Uuid>,
        created_at -> Timestamptz,
        expires_at -> Timestamptz,
    }
}

diesel::table! {
    secret_acl_history (id) {
        id -> Uuid,
        secret_id -> Uuid,
        actor_user_id -> Uuid,
        grantee_user_id -> Uuid,
        action -> Text,
        generation -> Int8,
        can_read -> Bool,
        can_use -> Bool,
        can_write -> Bool,
        can_manage -> Bool,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    secret_audit_events (id) {
        id -> Uuid,
        actor_user_id -> Nullable<Uuid>,
        secret_id -> Nullable<Uuid>,
        action -> Text,
        outcome -> Text,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    secret_bindings (id) {
        id -> Uuid,
        secret_id -> Uuid,
        session_id -> Uuid,
        launcher_id -> Uuid,
        created_by -> Uuid,
        operation -> Text,
        expires_at -> Timestamptz,
        generation -> Int8,
        revoked_at -> Nullable<Timestamptz>,
        created_at -> Timestamptz,
        version_id -> Uuid,
        env_name -> Text,
        proxy_token_id -> Nullable<Uuid>,
    }
}

diesel::table! {
    secret_coverage (object_id) {
        object_id -> Text,
        rule_generation -> Int8,
        object_generation -> Text,
    }
}

diesel::table! {
    secret_credentials (id) {
        id -> Uuid,
        user_id -> Uuid,
        token_hash -> Text,
        label -> Text,
        metadata_scope -> Bool,
        mutation_scope -> Bool,
        read_scope -> Bool,
        expires_at -> Timestamptz,
        revoked_at -> Nullable<Timestamptz>,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    secret_deposit_proposals (id) {
        id -> Uuid,
        owner_user_id -> Uuid,
        session_id -> Uuid,
        launcher_id -> Uuid,
        proxy_token_id -> Uuid,
        organization_id -> Uuid,
        state -> Text,
        metadata -> Jsonb,
        envelopes -> Nullable<Jsonb>,
        created_at -> Timestamptz,
        expires_at -> Timestamptz,
    }
}

diesel::table! {
    secret_enrollments (id) {
        id -> Uuid,
        user_id -> Uuid,
        device_hash -> Text,
        user_code -> Text,
        label -> Text,
        state -> Text,
        expires_at -> Timestamptz,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    secret_expunge_jobs (id) {
        id -> Uuid,
        organization_id -> Uuid,
        secret_id -> Uuid,
        requested_by -> Uuid,
        state -> Text,
        generation -> Int8,
        checkpoint -> Jsonb,
        receipt -> Jsonb,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    secret_grants (secret_id, grantee_user_id) {
        secret_id -> Uuid,
        grantee_user_id -> Uuid,
        can_read -> Bool,
        can_use -> Bool,
        can_write -> Bool,
        can_manage -> Bool,
        expires_at -> Nullable<Timestamptz>,
        generation -> Int8,
    }
}

diesel::table! {
    secret_mutations (actor_user_id, request_id) {
        actor_user_id -> Uuid,
        request_id -> Uuid,
        path -> Text,
        secret_id -> Uuid,
        created_at -> Timestamptz,
        binding_id -> Nullable<Uuid>,
    }
}

diesel::table! {
    secret_occurrences (rule_version_id, record_kind, record_id) {
        rule_version_id -> Uuid,
        record_kind -> Text,
        record_id -> Text,
        archive_generation -> Int8,
    }
}

diesel::table! {
    secret_outbox (id) {
        id -> Uuid,
        kind -> Text,
        target_id -> Uuid,
        generation -> Int8,
        payload -> Jsonb,
        processed_at -> Nullable<Timestamptz>,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    secret_redemption_tickets (id) {
        id -> Uuid,
        binding_id -> Uuid,
        proxy_token_id -> Uuid,
        token_hash -> Text,
        expires_at -> Timestamptz,
        consumed_at -> Nullable<Timestamptz>,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    secret_versions (id) {
        id -> Uuid,
        secret_id -> Uuid,
        ordinal -> Int4,
        encrypted_value -> Bytea,
        nonce -> Bytea,
        auth_tag -> Bytea,
        wrapped_dek -> Bytea,
        wrapping_key_id -> Text,
        crypto_format -> Int4,
        created_by -> Uuid,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    secrets (id) {
        id -> Uuid,
        organization_id -> Uuid,
        owner_user_id -> Uuid,
        namespace -> Text,
        name -> Text,
        description -> Text,
        current_version_id -> Nullable<Uuid>,
        system_tags -> Array<Nullable<Text>>,
        deleted_at -> Nullable<Timestamptz>,
        deleted_by -> Nullable<Uuid>,
        acl_generation -> Int8,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    secrets_generation (id) {
        id -> Int2,
        organization_id -> Uuid,
        generation -> Int8,
    }
}

diesel::table! {
    session_attention (session_id) {
        session_id -> Uuid,
        reply_id -> Uuid,
        reply_at -> Timestamp,
        generation -> Int8,
        preview -> Text,
    }
}

diesel::table! {
    session_attention_receipts (session_id, user_id) {
        session_id -> Uuid,
        user_id -> Uuid,
        seen_generation -> Int8,
        muted -> Bool,
    }
}

diesel::table! {
    session_attention_views (user_id, client_id) {
        user_id -> Uuid,
        client_id -> Uuid,
        session_id -> Uuid,
        expires_at -> Timestamptz,
    }
}

diesel::table! {
    session_continuations (id) {
        id -> Uuid,
        session_id -> Uuid,
        user_id -> Uuid,
        launcher_id -> Uuid,
        reset_at -> Timestamptz,
        prompt -> Text,
        #[max_length = 32]
        status -> Varchar,
        source_message -> Nullable<Text>,
        last_error -> Nullable<Text>,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        scheduled_at -> Nullable<Timestamp>,
        fired_at -> Nullable<Timestamp>,
        dropped_at -> Nullable<Timestamp>,
        cancelled_at -> Nullable<Timestamp>,
        #[max_length = 32]
        reason -> Varchar,
        applied_input_seq -> Nullable<Int8>,
    }
}

diesel::table! {
    session_disconnect_notifications (session_id) {
        session_id -> Uuid,
        input_seq -> Int8,
    }
}

diesel::table! {
    session_edit_stack_items (id) {
        id -> Uuid,
        session_id -> Uuid,
        created_by -> Uuid,
        title -> Text,
        body -> Text,
        source -> Nullable<Jsonb>,
        context -> Nullable<Jsonb>,
        image_data_url -> Nullable<Text>,
        #[max_length = 32]
        status -> Varchar,
        sent_client_msg_id -> Nullable<Uuid>,
        sent_at -> Nullable<Timestamp>,
        created_at -> Timestamp,
        updated_at -> Timestamp,
    }
}

diesel::table! {
    session_follow_heads (session_id) {
        session_id -> Uuid,
        sequence -> Int8,
    }
}

diesel::table! {
    session_follow_messages (session_id, sequence) {
        session_id -> Uuid,
        sequence -> Int8,
        message_id -> Uuid,
    }
}

diesel::table! {
    session_forwards (id) {
        id -> Uuid,
        session_id -> Uuid,
        port -> Int4,
        created_at -> Timestamp,
        public -> Bool,
    }
}

diesel::table! {
    session_members (id) {
        id -> Uuid,
        session_id -> Uuid,
        user_id -> Uuid,
        #[max_length = 20]
        role -> Varchar,
        created_at -> Timestamp,
    }
}

diesel::table! {
    session_retention_queue (session_id) {
        session_id -> Uuid,
        generation -> Int8,
        inserts -> Int8,
        dirty_since -> Timestamptz,
        last_attempted_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    session_spawn_policies (session_id) {
        session_id -> Uuid,
        approval_mode -> Text,
        max_children -> Int4,
        max_depth -> Int4,
        idle_timeout_seconds -> Int4,
        stop_on_parent_end -> Bool,
        first_approved_at -> Nullable<Timestamp>,
    }
}

diesel::table! {
    session_spawn_requests (id) {
        id -> Uuid,
        user_id -> Uuid,
        parent_session_id -> Uuid,
        launcher_id -> Uuid,
        request -> Jsonb,
        state -> Text,
        child_session_id -> Nullable<Uuid>,
        approved_by -> Nullable<Uuid>,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        error_code -> Nullable<Text>,
    }
}

diesel::table! {
    sessions (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 255]
        session_name -> Varchar,
        #[max_length = 255]
        session_key -> Varchar,
        working_directory -> Text,
        #[max_length = 50]
        status -> Varchar,
        last_activity -> Timestamp,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        #[max_length = 255]
        git_branch -> Nullable<Varchar>,
        total_cost_usd -> Float8,
        input_tokens -> Int8,
        output_tokens -> Int8,
        cache_creation_tokens -> Int8,
        cache_read_tokens -> Int8,
        #[max_length = 32]
        client_version -> Nullable<Varchar>,
        input_seq -> Int8,
        #[max_length = 255]
        hostname -> Varchar,
        launcher_id -> Nullable<Uuid>,
        #[max_length = 512]
        pr_url -> Nullable<Varchar>,
        #[max_length = 16]
        agent_type -> Varchar,
        #[max_length = 512]
        repo_url -> Nullable<Varchar>,
        scheduled_task_id -> Nullable<Uuid>,
        paused -> Bool,
        claude_args -> Jsonb,
        launch_failure_count -> Int4,
        last_launch_attempt_at -> Nullable<Timestamp>,
        launch_lease_until -> Nullable<Timestamp>,
        open_prs -> Jsonb,
        archived_at -> Nullable<Timestamp>,
        #[max_length = 128]
        last_model -> Nullable<Varchar>,
        #[max_length = 32]
        launcher_version -> Nullable<Varchar>,
        forked_from_session_id -> Nullable<Uuid>,
        fork_point_turn_id -> Nullable<Text>,
        fork_launch_pending -> Bool,
        fork_create_worktree -> Bool,
        last_messaged_at -> Timestamp,
        history_restore -> Nullable<Jsonb>,
        spawned_by -> Nullable<Uuid>,
        spawn_depth -> Int4,
        spawn_idle_timeout_seconds -> Nullable<Int4>,
        spawn_stop_on_parent_end -> Bool,
    }
}

diesel::table! {
    shared_host_grants (host_id, user_id) {
        host_id -> Uuid,
        user_id -> Uuid,
        role -> Text,
    }
}

diesel::table! {
    shared_host_org_members (organization_id, user_id) {
        organization_id -> Uuid,
        user_id -> Uuid,
        role -> Text,
    }
}

diesel::table! {
    shared_host_organization (id) {
        id -> Uuid,
        name -> Text,
    }
}

diesel::table! {
    shared_host_sessions (session_id) {
        session_id -> Uuid,
        host_id -> Uuid,
        generation -> Int8,
        desired_running -> Bool,
        resume -> Bool,
        token_id -> Nullable<Uuid>,
        phase -> Text,
        failure_reason -> Nullable<Text>,
        delete_record_costs -> Nullable<Bool>,
    }
}

diesel::table! {
    shared_host_transfer_offers (host_id) {
        host_id -> Uuid,
        offer_id -> Uuid,
        requested_by -> Uuid,
        recipient_user_id -> Nullable<Uuid>,
        recipient_org_id -> Nullable<Uuid>,
        expires_at -> Timestamptz,
    }
}

diesel::table! {
    shared_hosts (id) {
        id -> Uuid,
        name -> Text,
        owner_user_id -> Nullable<Uuid>,
        organization_id -> Nullable<Uuid>,
        audience -> Text,
        max_sessions -> Int4,
        draining -> Bool,
        machine_token_hash -> Nullable<Text>,
        enrollment_code_hash -> Nullable<Text>,
        enrollment_expires_at -> Nullable<Timestamptz>,
        last_seen_at -> Nullable<Timestamptz>,
        controller_version -> Nullable<Text>,
        observed_running -> Nullable<Int4>,
        restart_generation -> Int8,
        restart_ack_generation -> Int8,
        recovery_required -> Bool,
    }
}

diesel::table! {
    turn_metrics (id) {
        id -> Uuid,
        session_id -> Nullable<Uuid>,
        user_message_id -> Nullable<Uuid>,
        agent_type -> Text,
        model -> Nullable<Text>,
        service_tier -> Nullable<Text>,
        started_at -> Timestamptz,
        first_token_at -> Nullable<Timestamptz>,
        completed_at -> Nullable<Timestamptz>,
        ttft_ms -> Nullable<Int8>,
        total_duration_ms -> Nullable<Int8>,
        generation_duration_ms -> Nullable<Int8>,
        max_inter_token_gap_ms -> Nullable<Int8>,
        input_tokens -> Int8,
        output_tokens -> Int8,
        cache_creation_tokens -> Int8,
        cache_read_tokens -> Int8,
        thinking_tokens -> Int8,
        stop_reason -> Nullable<Text>,
        is_error -> Bool,
        tool_call_count -> Int4,
        stream_restarts -> Int4,
        total_cost_usd -> Nullable<Float8>,
        created_at -> Timestamptz,
        user_id -> Uuid,
        subagent_tokens -> Int8,
        model_context_window -> Nullable<Int8>,
        context_snapshot_tokens -> Nullable<Int8>,
    }
}

diesel::table! {
    user_identities (id) {
        id -> Uuid,
        user_id -> Uuid,
        #[max_length = 32]
        provider -> Varchar,
        #[max_length = 255]
        subject -> Varchar,
        #[max_length = 255]
        email -> Nullable<Varchar>,
        created_at -> Timestamp,
        #[max_length = 255]
        handle -> Nullable<Varchar>,
        email_verified -> Bool,
        last_seen_at -> Nullable<Timestamp>,
    }
}

diesel::table! {
    users (id) {
        id -> Uuid,
        #[max_length = 255]
        email -> Varchar,
        #[max_length = 255]
        name -> Nullable<Varchar>,
        avatar_url -> Nullable<Text>,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        is_admin -> Bool,
        disabled -> Bool,
        ban_reason -> Nullable<Text>,
        notification_prefs -> Nullable<Jsonb>,
        #[max_length = 64]
        nickname -> Nullable<Varchar>,
    }
}

diesel::table! {
    web_push_keys (id) {
        id -> Bool,
        private_key -> Text,
    }
}

diesel::table! {
    working_group_lanes (id) {
        id -> Uuid,
        group_id -> Uuid,
        session_id -> Uuid,
        #[max_length = 16]
        role -> Varchar,
        position -> Int4,
        status_line -> Nullable<Text>,
        status_updated_at -> Nullable<Timestamp>,
        created_at -> Timestamp,
        summary -> Nullable<Text>,
        summary_updated_at -> Nullable<Timestamp>,
    }
}

diesel::table! {
    working_groups (id) {
        id -> Uuid,
        owner_id -> Uuid,
        name -> Text,
        goal -> Nullable<Text>,
        created_at -> Timestamp,
        updated_at -> Timestamp,
        summarizer_model -> Nullable<Text>,
    }
}

diesel::joinable!(claude_result_cost_ledger -> sessions (session_id));
diesel::joinable!(custom_subdomains -> sessions (session_id));
diesel::joinable!(custom_subdomains -> users (created_by));
diesel::joinable!(deleted_session_costs -> users (user_id));
diesel::joinable!(forward_subdomains -> sessions (session_id));
diesel::joinable!(launcher_daemon_epochs -> users (user_id));
diesel::joinable!(launcher_launch_receipts -> users (user_id));
diesel::joinable!(linked_client_enrollments -> users (user_id));
diesel::joinable!(linked_client_grants -> users (user_id));
diesel::joinable!(linked_ws_tickets -> linked_client_grants (grant_id));
diesel::joinable!(linked_ws_tickets -> proxy_auth_tokens (token_id));
diesel::joinable!(linked_ws_tickets -> users (user_id));
diesel::joinable!(managed_permission_decisions -> sessions (session_id));
diesel::joinable!(managed_permission_decisions -> users (actor_id));
diesel::joinable!(messages -> sessions (session_id));
diesel::joinable!(messages -> users (user_id));
diesel::joinable!(pebble_deliveries -> pebble_webhooks (webhook_id));
diesel::joinable!(pebble_webhooks -> sessions (target_session_id));
diesel::joinable!(pebble_webhooks -> users (user_id));
diesel::joinable!(pending_inputs -> sessions (session_id));
diesel::joinable!(pending_permission_requests -> sessions (session_id));
diesel::joinable!(portal_connections -> users (user_id));
diesel::joinable!(proxy_auth_tokens -> sessions (session_id));
diesel::joinable!(proxy_auth_tokens -> users (user_id));
diesel::joinable!(push_subscriptions -> users (user_id));
diesel::joinable!(schedule_access_requests -> sessions (session_id));
diesel::joinable!(schedule_session_grants -> scheduled_tasks (task_id));
diesel::joinable!(schedule_session_grants -> sessions (session_id));
diesel::joinable!(scheduled_input_receipts -> scheduled_task_runs (run_id));
diesel::joinable!(scheduled_input_receipts -> users (user_id));
diesel::joinable!(scheduled_task_runs -> scheduled_tasks (task_id));
diesel::joinable!(scheduled_task_runs -> users (user_id));
diesel::joinable!(scheduled_tasks -> users (user_id));
diesel::joinable!(secret_access_request_groups -> secret_access_requests (request_id));
diesel::joinable!(secret_access_requests -> messages (notice_message_id));
diesel::joinable!(secret_access_requests -> proxy_auth_tokens (proxy_token_id));
diesel::joinable!(secret_access_requests -> secret_bindings (binding_id));
diesel::joinable!(secret_access_requests -> secrets (secret_id));
diesel::joinable!(secret_access_requests -> sessions (session_id));
diesel::joinable!(secret_access_requests -> users (owner_user_id));
diesel::joinable!(secret_acl_history -> secrets (secret_id));
diesel::joinable!(secret_audit_events -> secrets (secret_id));
diesel::joinable!(secret_audit_events -> users (actor_user_id));
diesel::joinable!(secret_bindings -> proxy_auth_tokens (proxy_token_id));
diesel::joinable!(secret_bindings -> secrets (secret_id));
diesel::joinable!(secret_bindings -> sessions (session_id));
diesel::joinable!(secret_bindings -> users (created_by));
diesel::joinable!(secret_credentials -> users (user_id));
diesel::joinable!(secret_deposit_proposals -> sessions (session_id));
diesel::joinable!(secret_deposit_proposals -> users (owner_user_id));
diesel::joinable!(secret_enrollments -> users (user_id));
diesel::joinable!(secret_expunge_jobs -> secrets (secret_id));
diesel::joinable!(secret_expunge_jobs -> users (requested_by));
diesel::joinable!(secret_grants -> secrets (secret_id));
diesel::joinable!(secret_grants -> users (grantee_user_id));
diesel::joinable!(secret_mutations -> secret_bindings (binding_id));
diesel::joinable!(secret_mutations -> secrets (secret_id));
diesel::joinable!(secret_mutations -> users (actor_user_id));
diesel::joinable!(secret_occurrences -> secret_versions (rule_version_id));
diesel::joinable!(secret_redemption_tickets -> proxy_auth_tokens (proxy_token_id));
diesel::joinable!(secret_redemption_tickets -> secret_bindings (binding_id));
diesel::joinable!(secret_versions -> users (created_by));
diesel::joinable!(session_attention -> sessions (session_id));
diesel::joinable!(session_attention_receipts -> sessions (session_id));
diesel::joinable!(session_attention_receipts -> users (user_id));
diesel::joinable!(session_attention_views -> sessions (session_id));
diesel::joinable!(session_attention_views -> users (user_id));
diesel::joinable!(session_continuations -> sessions (session_id));
diesel::joinable!(session_continuations -> users (user_id));
diesel::joinable!(session_disconnect_notifications -> sessions (session_id));
diesel::joinable!(session_edit_stack_items -> sessions (session_id));
diesel::joinable!(session_edit_stack_items -> users (created_by));
diesel::joinable!(session_follow_heads -> sessions (session_id));
diesel::joinable!(session_follow_messages -> sessions (session_id));
diesel::joinable!(session_forwards -> sessions (session_id));
diesel::joinable!(session_members -> sessions (session_id));
diesel::joinable!(session_members -> users (user_id));
diesel::joinable!(session_retention_queue -> sessions (session_id));
diesel::joinable!(session_spawn_policies -> sessions (session_id));
diesel::joinable!(sessions -> users (user_id));
diesel::joinable!(shared_host_grants -> shared_hosts (host_id));
diesel::joinable!(shared_host_grants -> users (user_id));
diesel::joinable!(shared_host_org_members -> shared_host_organization (organization_id));
diesel::joinable!(shared_host_org_members -> users (user_id));
diesel::joinable!(shared_host_sessions -> proxy_auth_tokens (token_id));
diesel::joinable!(shared_host_sessions -> sessions (session_id));
diesel::joinable!(shared_host_sessions -> shared_hosts (host_id));
diesel::joinable!(shared_host_transfer_offers -> shared_host_organization (recipient_org_id));
diesel::joinable!(shared_host_transfer_offers -> shared_hosts (host_id));
diesel::joinable!(shared_hosts -> shared_host_organization (organization_id));
diesel::joinable!(shared_hosts -> users (owner_user_id));
diesel::joinable!(turn_metrics -> messages (user_message_id));
diesel::joinable!(turn_metrics -> sessions (session_id));
diesel::joinable!(turn_metrics -> users (user_id));
diesel::joinable!(user_identities -> users (user_id));
diesel::joinable!(working_group_lanes -> sessions (session_id));
diesel::joinable!(working_group_lanes -> working_groups (group_id));
diesel::joinable!(working_groups -> users (owner_id));

diesel::allow_tables_to_appear_in_same_query!(
    audit_events,
    claude_result_cost_ledger,
    custom_subdomains,
    deleted_session_costs,
    federation_policy,
    forward_subdomains,
    launcher_daemon_epochs,
    launcher_launch_receipts,
    linked_client_enrollments,
    linked_client_grants,
    linked_ws_tickets,
    managed_permission_decisions,
    messages,
    pebble_deliveries,
    pebble_webhooks,
    pending_inputs,
    pending_permission_requests,
    portal_connections,
    portal_instance,
    proxy_auth_tokens,
    push_subscriptions,
    schedule_access_requests,
    schedule_session_grants,
    scheduled_input_receipts,
    scheduled_task_runs,
    scheduled_tasks,
    secret_access_request_groups,
    secret_access_requests,
    secret_acl_history,
    secret_audit_events,
    secret_bindings,
    secret_coverage,
    secret_credentials,
    secret_deposit_proposals,
    secret_enrollments,
    secret_expunge_jobs,
    secret_grants,
    secret_mutations,
    secret_occurrences,
    secret_outbox,
    secret_redemption_tickets,
    secret_versions,
    secrets,
    secrets_generation,
    session_attention,
    session_attention_receipts,
    session_attention_views,
    session_continuations,
    session_disconnect_notifications,
    session_edit_stack_items,
    session_follow_heads,
    session_follow_messages,
    session_forwards,
    session_members,
    session_retention_queue,
    session_spawn_policies,
    session_spawn_requests,
    sessions,
    shared_host_grants,
    shared_host_org_members,
    shared_host_organization,
    shared_host_sessions,
    shared_host_transfer_offers,
    shared_hosts,
    turn_metrics,
    user_identities,
    users,
    web_push_keys,
    working_group_lanes,
    working_groups,
);
