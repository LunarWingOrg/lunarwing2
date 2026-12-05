//! Engine v2 bridge — connects `lunarwing_engine` to existing infrastructure.
//!
//! Strategy C: parallel deployment. When `ENGINE_V2=true`, user messages
//! route through the engine instead of the existing agentic loop. All
//! existing behavior is unchanged when the flag is off.

mod action_images;
pub mod auth_manager;
mod effect_adapter;
mod generated_images;
mod llm_adapter;
pub mod router;
pub mod skill_migration;
pub mod ssh;
pub mod ssh_agent;
pub mod ssh_api;
pub mod ssh_client;
pub mod ssh_hostkeys;
pub mod ssh_kex;
pub mod ssh_secrets;
mod store_adapter;

pub use effect_adapter::EffectBridgeAdapter;
pub use router::{
    // DTO types
    EngineMissionDetail,
    EngineMissionHistory,
    EngineMissionInfo,
    EngineMissionRun,
    EngineProjectInfo,
    EngineStepInfo,
    EngineThreadDetail,
    EngineThreadInfo,
    // Interrupt acknowledgement text shared with the dispatch layer
    INTERRUPTED_RESPONSE,
    NOTHING_TO_INTERRUPT_RESPONSE,
    SkillProposal,
    SkillPublishResult,
    // Action handlers
    approve_skill_patch,
    approve_skill_proposal,
    clear_engine_pending_auth,
    find_engine_approval_gate_for_request,
    // Query functions
    fire_engine_mission,
    fire_engine_webhook_mission,
    gate_wait_diagnostics,
    get_engine_mission,
    get_engine_mission_history_by_name,
    get_engine_pending_approval,
    get_engine_pending_auth,
    get_engine_pending_gate,
    get_engine_project,
    get_engine_thread,
    handle_approval,
    handle_clear,
    handle_exec_approval,
    handle_expected,
    handle_interrupt,
    handle_new_thread,
    handle_steer,
    handle_with_engine,
    has_active_engine_thread,
    has_interruptible_engine_state,
    has_matching_engine_approval,
    has_pending_auth,
    // Initialization
    init_engine,
    is_engine_v2_enabled,
    list_engine_missions,
    list_engine_missions_for_user,
    list_engine_pending_gates,
    list_engine_projects,
    list_engine_thread_events,
    list_engine_thread_steps,
    list_engine_threads,
    // B-1: self-improving skills — pending-patch approval surface
    list_pending_skill_patches,
    // B-1/B-2/B-3: unified skill proposals surface (kind-discriminated)
    list_pending_skill_proposals,
    pause_engine_mission,
    publish_skill,
    reject_skill_patch,
    reject_skill_proposal,
    resolve_engine_auth_callback,
    resolve_gate,
    resume_engine_mission,
    should_route_to_engine_v2,
};

#[cfg(feature = "libsql")]
pub use router::reset_engine_state;
