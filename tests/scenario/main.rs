//! Multi-store real-scenario e2e tests, aggregated into one crate to
//! cut per-file link overhead (tests-reorg 2026-11-10 layout).

#[path = "../common/mod.rs"]
mod common;

#[path = "../kafka_front_common/mod.rs"]
mod kafka_front_common;

#[path = "../scenario_common/mod.rs"]
mod scenario_common;

mod scenario_airline_seatmap_upgrade_e2e;
mod scenario_alert_tail_xread_block_e2e;
mod scenario_attendance_clock_funcs_e2e;
mod scenario_auction_ladder_zrange_e2e;
mod scenario_auction_standby_bzpop_e2e;
mod scenario_audience_scan_retire_e2e;
mod scenario_audit_archive_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_bank_2pc_cluster_e2e;
mod scenario_bank_reconciliation_fullouter_e2e;
#[cfg(feature = "turso-engine")]
mod scenario_bi_session_handshake_e2e;
mod scenario_blackfriday_pipeline_e2e;
mod scenario_border_screening_subquery_e2e;
mod scenario_cart_json_vector_e2e;
mod scenario_cashier_abort_discard_e2e;
mod scenario_cdn_edge_logs_e2e;
mod scenario_chat_edit_history_e2e;
mod scenario_chat_offline_e2e;
mod scenario_checkout_watch_e2e;
mod scenario_checkpoint_dr_e2e;
mod scenario_clinic_slots_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_cluster_migrate_list_e2e;
mod scenario_config_center_e2e;
mod scenario_consumer_fleet_churn_e2e;
mod scenario_consumer_fleet_metadata_e2e;
mod scenario_content_moderation_queue_e2e;
mod scenario_coupon_batch_multi_exec_e2e;
mod scenario_coupon_exat_window_e2e;
mod scenario_courier_dispatch_e2e;
mod scenario_course_enrollment_join_e2e;
mod scenario_crypto_exchange_candles_e2e;
mod scenario_customer_upsert_bulk_e2e;
mod scenario_data_lake_export_lifecycle_e2e;
mod scenario_delay_jobs_e2e;
mod scenario_deli_counter_queue_e2e;
mod scenario_dispatch_blocking_e2e;
mod scenario_dns_record_zone_e2e;
mod scenario_donation_audit_aggdistinct_e2e;
mod scenario_dr_drill_rpo_audit_e2e;
mod scenario_draft_editor_rollback_e2e;
mod scenario_election_ballots_e2e;
mod scenario_energy_settlement_ledger_e2e;
mod scenario_es_bulk_reindex_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_es_health_init_census_e2e;
mod scenario_event_platform_topic_admin_e2e;
mod scenario_event_sourcing_e2e;
mod scenario_exchange_orderbook_e2e;
mod scenario_factory_reset_flushdb_e2e;
mod scenario_fantasy_league_zunion_e2e;
mod scenario_feature_flag_rollout_e2e;
mod scenario_festival_program_mustnot_e2e;
mod scenario_flag_doc_json_nx_xx_e2e;
mod scenario_flash_sale_e2e;
mod scenario_fleet_coordinator_onboarding_e2e;
mod scenario_flight_ground_e2e;
mod scenario_fraud_ring_detection_e2e;
mod scenario_game_season_e2e;
mod scenario_gdpr_erase_e2e;
mod scenario_grade_curve_case_having_e2e;
mod scenario_hotel_calendar_e2e;
mod scenario_hotel_row_lock_hold_e2e;
mod scenario_idempotent_migration_script_e2e;
mod scenario_idle_session_seal_xidle_e2e;
mod scenario_image_thumbnail_pipeline_e2e;
mod scenario_index_lifecycle_cat_bulk_e2e;
mod scenario_insurance_claims_e2e;
mod scenario_inventory_e2e;
mod scenario_invoice_formatting_funcs_e2e;
mod scenario_iot_columnar_analytics_e2e;
mod scenario_iot_telemetry_e2e;
mod scenario_job_board_search_e2e;
mod scenario_job_scheduler_cron_e2e;
mod scenario_kafka_autocreate_registry_e2e;
mod scenario_kafka_consumer_e2e;
mod scenario_kafka_fenced_commit_e2e;
mod scenario_kafka_leader_assignment_e2e;
mod scenario_kafka_offset_epoch_e2e;
mod scenario_kafka_session_expiry_rebalance_e2e;
mod scenario_key_lifecycle_e2e;
mod scenario_lake_listing_audit_e2e;
mod scenario_leaderboard_trim_dml_limit_e2e;
mod scenario_lease_ttl_patrol_e2e;
mod scenario_lexicon_prune_bylex_e2e;
mod scenario_lite_dlq_contract_e2e;
mod scenario_lite_fanin_group_retire_e2e;
mod scenario_lite_gc_redelivery_e2e;
mod scenario_log_index_rollover_e2e;
mod scenario_log_pipeline_e2e;
mod scenario_loyalty_tier_sunset_e2e;
mod scenario_loyalty_upsert_e2e;
mod scenario_media_archive_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_metrics_census_raft_kv_e2e;
mod scenario_metrics_rollup_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_multistore_failover_e2e;
mod scenario_namespace_rebrand_e2e;
mod scenario_nightshift_handoff_blmove_e2e;
mod scenario_object_store_hardening_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_observability_drill_e2e;
mod scenario_omnichannel_setops_e2e;
mod scenario_ops_console_server_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_ops_dashboard_cluster_e2e;
mod scenario_order_history_prepared_pagination_e2e;
mod scenario_order_intake_sequences_e2e;
mod scenario_order_pipeline_e2e;
mod scenario_ordered_ticket_queue_e2e;
mod scenario_org_chart_json_e2e;
mod scenario_parcel_backlog_xinfo_e2e;
mod scenario_partner_export_funcs_e2e;
mod scenario_payment_ledger_e2e;
mod scenario_print_spooler_lpop_count_e2e;
mod scenario_product_search_ab_e2e;
mod scenario_product_search_autocomplete_e2e;
mod scenario_profile_merge_vector_attrs_e2e;
mod scenario_push_news_e2e;
mod scenario_rate_limit_token_bucket_e2e;
mod scenario_reco_vector_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_redirect_metrics_backup_e2e;
mod scenario_regulatory_typed_report_e2e;
mod scenario_rename_typed_families_e2e;
mod scenario_replay_rewind_consumer_e2e;
mod scenario_review_analytics_es_e2e;
mod scenario_ride_hailing_match_e2e;
mod scenario_risk_control_e2e;
mod scenario_rocksmq_http_contract_e2e;
mod scenario_roster_groupconcat_e2e;
mod scenario_s3_expect_continue_incomplete_e2e;
#[cfg(feature = "turso-engine")]
mod scenario_saas_dual_engine_turso_e2e;
mod scenario_saga_compensation_e2e;
mod scenario_sales_report_cte_e2e;
mod scenario_schema_audit_show_e2e;
mod scenario_score_guard_zadd_flags_e2e;
mod scenario_search_bm25_doclen_e2e;
mod scenario_search_index_contract_e2e;
mod scenario_security_log_drill_e2e;
mod scenario_sensor_alarm_bitmap_e2e;
mod scenario_session_flag_matrix_e2e;
mod scenario_session_profile_e2e;
mod scenario_shard_route_xpick_e2e;
mod scenario_shift_schedule_datetime_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_slot_dryrun_asking_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_slot_migration_drill_e2e;
mod scenario_smartmeter_grid_e2e;
mod scenario_social_feed_e2e;
mod scenario_social_union_feed_e2e;
mod scenario_sports_playoff_seeding_e2e;
#[cfg(feature = "turso-engine")]
mod scenario_sql_conjunct_join_null_e2e;
mod scenario_sql_dr_checkpoint_e2e;
mod scenario_sql_multirow_insert_e2e;
mod scenario_sql_pk_lookup_plan_e2e;
#[cfg(feature = "legacy-raft")]
mod scenario_sqlrpc_twopc_e2e;
mod scenario_stale_consumer_triage_e2e;
mod scenario_starrocks_vendor_contract_e2e;
mod scenario_stream_compaction_e2e;
mod scenario_subscription_renewal_e2e;
mod scenario_tags_terms_filter_e2e;
mod scenario_telecom_cdr_batch_spool_e2e;
mod scenario_telemetry_longpoll_fetch_e2e;
mod scenario_telemetry_ring_buffer_e2e;
mod scenario_telemetry_shard_topics_lite_e2e;
mod scenario_tenant_token_sasl_e2e;
mod scenario_ticket_redelivery_e2e;
mod scenario_ticket_seats_e2e;
mod scenario_topic_admin_validation_e2e;
#[cfg(feature = "turso-engine")]
mod scenario_turso_tenant_lifecycle_e2e;
mod scenario_url_shortener_slug_e2e;
mod scenario_vector_capacity_gauge_e2e;
mod scenario_vector_dedup_cleanup_e2e;
mod scenario_versioned_config_publish_e2e;
mod scenario_video_streaming_range_e2e;
mod scenario_visual_search_knn_e2e;
mod scenario_visual_sql_ann_e2e;
mod scenario_waitlist_lpos_lmpop_dispatch_e2e;
#[cfg(feature = "turso-engine")]
mod scenario_warehouse_schema_migration_e2e;
mod scenario_warehouse_wave_pick_e2e;
mod scenario_warranty_ttl_fences_e2e;
mod full_ops_interop_e2e;
mod scenario_watch_json_crossfront_e2e;
