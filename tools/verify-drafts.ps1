# Run only synthetic drafts and hidden, non-interactive UIA fixtures.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$run = Join-Path $root ('artifacts\drafts-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $run | Out-Null
$saved = @{}
foreach ($key in 'TEMP','TMP','GLOBALUNDO_CAPTURE_ARTIFACTS','CARGO_TARGET_DIR','CARGO_HOME','RUSTUP_HOME','PATH') {
    $saved[$key] = [Environment]::GetEnvironmentVariable($key)
}
try {
    $env:TEMP = $env:TMP = $env:GLOBALUNDO_CAPTURE_ARTIFACTS = $run
    $cargo = Join-Path $PSScriptRoot 'cargo.ps1'
    $common = @('test','--locked','-j','2')
    $options = @('--','--nocapture','--test-threads=1')
    Write-Host "防丢稿验收目录 $run"
    $ErrorActionPreference = 'Continue'
    & $cargo -CargoArguments ($common + @('--test','draft_recovery') + $options) 2>&1 |
        Tee-Object -FilePath (Join-Path $run 'drafts.log')
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($code -ne 0) { throw '合成稿件验收失败。' }

    $cases = @(
        'backend::scheduling_tests::final_value_after_a_burst_can_be_read_before_a_quick_clear'
        'backend::scheduling_tests::recovery_retries_without_new_keys_and_stops_after_two_probes'
        'backend::scheduling_tests::focus_probe_rechecks_transient_failures_once_without_polling'
        'backend::scheduling_tests::focus_probe_cancels_retries_on_protection_navigation_or_focus_change'
        'platform::uia::uia_fragment_tests::hidden_probe_rechecks_identity_and_never_reads_unverified_text'
        'platform::uia::uia_fragment_tests::hidden_fragment_requires_explicit_false_for_discovery_and_reading'
        'platform::uia::uia_fragment_tests::hidden_system_edit_password_metadata'
        'backend::storage_tests::locked_mail_survives_failed_save_and_followup_without_plaintext_or_false_success'
        'backend::storage_tests::failed_lock_wipes_keys_hides_history_and_retries_encrypted_snapshot_without_input'
        'backend::storage_tests::writable_again_retries_both_store_types_without_new_input'
        'backend::storage_tests::invalid_vault_or_mail_cannot_replace_verified_data_on_unlock'
        'backend::storage_tests::normal_shutdown_flushes_pending_draft_before_its_timer'
        'backend::storage_tests::failed_setup_does_not_publish_a_vault_without_its_database'
        'backend::storage_tests::system_lock_and_suspend_messages_only_match_session_lock_or_power_suspend'
        'core::vault::tests::partial_mail_batch_replays_only_unconfirmed_frames'
        'platform::uia::uia_fragment_tests::hidden_writer_saves_verified_draft_during_stalled_read'
        'platform::uia::uia_fragment_tests::hidden_current_and_virtual_reads_still_wait_for_provider'
        'platform::uia::uia_fragment_tests::hidden_draft_protection_checks_before_and_after_departed_read'
        'platform::uia::uia_fragment_tests::hidden_recovery_preserves_only_verified_committed_text_once'
        'platform::uia::uia_fragment_tests::hidden_same_window_value_boundary_requires_two_verified_targets'
        'platform::uia::uia_fragment_tests::hidden_cross_process_uia_timeout_keeps_last_verified_snapshot'
    )
    $log = Join-Path $run 'hidden.log'
    $ErrorActionPreference = 'Continue'
    & $cargo -CargoArguments ($common + '--lib' + $options + @('--include-ignored','--exact') + $cases) 2>&1 |
        Tee-Object -FilePath $log
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($code -ne 0 -or !(Select-String -LiteralPath $log -SimpleMatch "test result: ok. $($cases.Count) passed" -Quiet)) {
        throw '隐藏窗口或重试测试失败，或有用例未执行。'
    }
    $ui = Join-Path $run 'lock-ui.log'
    $lockTest = 'app::tests::vault_all_lock_triggers_hide_history_clear_thumbnails_and_report_pending_disk_writes'
    $ErrorActionPreference = 'Continue'
    & $cargo -CargoArguments ($common + @('--bin','global-undo') + $options + @('--exact',$lockTest)) 2>&1 |
        Tee-Object -FilePath $ui
    $code = $LASTEXITCODE
    $ErrorActionPreference = 'Stop'
    if ($code -ne 0 -or !(Select-String -LiteralPath $ui -SimpleMatch 'test result: ok. 1 passed' -Quiet)) {
        throw '锁定与写盘错误的离屏界面验收未通过。'
    }
} finally {
    foreach ($key in $saved.Keys) { [Environment]::SetEnvironmentVariable($key, $saved[$key]) }
}
