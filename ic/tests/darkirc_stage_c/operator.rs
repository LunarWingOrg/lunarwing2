//! Exercise the CLI, both lock wrappers, release attestation and a fresh helper
//! process on each invocation. The private runner provides the accounts.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};

use lunarwing::darkirc_key_manager::{MAX_CLOCK_SKEW_SECONDS, MIGRATION_FILE};
use serde_json::Value;

use super::{
    DriverResult, ExchangeState, Pair, Tenant, activated_pair, assert_absent,
    install_unrelated_contact, install_unrelated_stage_a, installed_field, require_sandbox,
};

struct Operator<'a> {
    tenant: &'a Tenant,
    init: &'static str,
}

impl Operator<'_> {
    fn command(&self, operation: &str) -> Command {
        let mut cmd = Command::new("bash");
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LUNARWING_DARKIRC_STAGE_C_SANDBOX", "1")
            .env("TEST_INIT", self.init)
            .arg("scripts/darkirc-stage-c-operator.sh")
            .args([&self.tenant.name, &self.tenant.scope])
            .arg(operation);
        // Use the same transport-capable helper to open and confirm. Resume,
        // recovery, retirement and migration still use the shipped helper.
        if matches!(operation, "begin-verification" | "confirm-verification") {
            cmd.env("TEST_HELPER", "isolated");
        }
        cmd
    }

    fn verification(&self, verb: &str) -> Command {
        let mut cmd = self.command(verb);
        cmd.args(["--contact", "bob", "--enable-stage-c", "--json"]);
        cmd
    }

    fn confirm_at(&self, observed_at: i64, decided_at: i64) -> Command {
        let mut cmd = self.verification("confirm-verification");
        cmd.env("TEST_DM_TIMES", format!("{observed_at} {decided_at}"));
        cmd
    }

    fn recover_blocked(&self, state: ExchangeState, intent: &Value) -> DriverResult<()> {
        json(&mut self.command("recover"))?;
        let ledger = self.tenant.ledger()?;
        let contact = &ledger.contacts["bob"];
        assert_eq!(contact.state, state.as_str());
        assert_eq!(contact.rollback_tx_id, intent["transaction_id"]);
        assert_eq!(contact.activation_deadline, intent["verification_deadline"]);
        let snapshot = self
            .tenant
            .dir
            .join("key-exchange/rollback")
            .join(format!("{}.toml", contact.rollback_tx_id));
        assert_eq!(snapshot.metadata()?.permissions().mode() & 0o777, 0o600);
        refused(
            &mut self.command("export-migration"),
            "unfinished transaction",
        )?;
        assert!(!self.tenant.dir.join(MIGRATION_FILE).exists());
        Ok(())
    }

    fn retire_and_recover(&self, pair: &Pair) -> DriverResult<()> {
        let retired = json(&mut self.verification("retire-verification"))?;
        assert_eq!(retired["outcome"], "retired");
        self.recover_retired(pair)
    }

    fn recover_retired(&self, pair: &Pair) -> DriverResult<()> {
        json(&mut self.command("recover"))?;
        let ledger = self.tenant.ledger()?;
        assert!(!ledger.contacts.contains_key("bob"));
        for offer in [pair.plan.a_offer, pair.plan.b_offer] {
            assert_eq!(ledger.consumed_exchange_ids[offer].state, "Cancelled");
        }
        refused(self.command("status").arg("bob"), "contact not found")?;
        assert_absent(&self.tenant.dir, &[&pair.plan.a_keys.private])?;
        assert_eq!(
            json(&mut self.command("migration-ready"))?["status"],
            "ready"
        );
        Ok(())
    }
}

fn checked(command: &mut Command) -> DriverResult<Output> {
    require_sandbox()?;
    let output = command.output()?;
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        for needle in [
            "stage-c-request:",
            "stage-c-reply:",
            "my_dm_chacha_secret",
            &super::keypair(21).private,
            &super::keypair(23).private,
            &super::keypair(31).private,
            &super::keypair(33).private,
        ] {
            assert!(
                !text.contains(needle),
                "operator output contained private material"
            );
        }
    }
    Ok(output)
}

fn success(command: &mut Command) -> DriverResult<Vec<u8>> {
    let output = checked(command)?;
    if !output.status.success() {
        return Err(format!(
            "operator command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(output.stdout)
}

fn json(command: &mut Command) -> DriverResult<Value> {
    Ok(serde_json::from_slice(&success(command)?)?)
}

fn refused(command: &mut Command, expected: &str) -> DriverResult<()> {
    let output = checked(command)?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(expected),
        "unexpected refusal"
    );
    Ok(())
}

// The helper writes its JSON after the operation. Fail that write while
// keeping stderr available to the operator.
fn lose_response(command: &mut Command, guidance: &str) -> DriverResult<()> {
    let full = OpenOptions::new().write(true).open("/dev/full")?;
    let output = checked(command.stdout(full))?;
    assert!(!output.status.success());
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("filesystem operation failed"));
    assert!(message.contains("outcome unknown"));
    assert!(message.contains("recover") && message.contains("inspect"));
    assert!(message.contains(guidance));
    Ok(())
}

fn assert_no_payload(pair: &Pair) -> DriverResult<()> {
    for tenant in [&pair.a, &pair.b] {
        assert_absent(&tenant.dir, &["stage-c-request:", "stage-c-reply:"])?;
    }
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_recovers_activation_across_parser_close_and_record_failure() -> DriverResult<()> {
    for init in ["systemd", "openrc"] {
        for mode in ["early", "late", "unavailable", "intended"] {
            check_activation_recovery(init, mode)?;
        }
    }
    Ok(())
}

fn check_activation_recovery(init: &'static str, mode: &str) -> DriverResult<()> {
    let slug = format!("op-b-{}-{}", &init[..1], &mode[..1]);
    let pair = activated_pair(&slug)?;
    let tenant = &pair.a;
    let bob = tenant.ledger()?.contacts["bob"].clone();
    let bob_key = installed_field(tenant, "bob", "dm_chacha_public")?;
    let other = install_unrelated_stage_a(tenant, &slug)?;
    let op = Operator { tenant, init };
    let command = |verb| {
        let mut cmd = op.command(verb);
        cmd.args(["--exchange-id", other.plan.a_offer]);
        cmd
    };
    let restarts = std::path::Path::new("/home/.stage-c")
        .join(&tenant.name)
        .join("restarts");
    let mut activate = command("activate");
    let response = if mode == "intended" {
        let output = checked(activate.env("TEST_ACTIVATION_FAULT", "intended"))?;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("no service was restarted"));
        assert!(stderr.contains("rollback-activation"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("services restarted"));
        assert!(!restarts.exists());
        output.stdout
    } else {
        let response = success(activate.env("TEST_LOADER_MODE", mode))?;
        assert_eq!(fs::read_to_string(&restarts)?.lines().count(), 2);
        response
    };
    let opened: Value = serde_json::from_str(
        std::str::from_utf8(&response)?
            .lines()
            .next()
            .ok_or("missing activation intent")?,
    )?;
    let before = tenant.ledger_bytes()?;
    let intent = tenant.ledger()?.contacts["carol"].clone();
    assert_eq!(intent.state, "Installed");
    assert!(intent.activation_deadline > 0 && !intent.rollback_tx_id.is_empty());
    assert_eq!(intent.activation_deadline, opened["activation_deadline"]);
    assert_eq!(intent.rollback_tx_id, opened["transaction_id"]);
    let snapshot = tenant
        .dir
        .join("key-exchange/rollback")
        .join(format!("{}.toml", intent.rollback_tx_id));
    assert!(snapshot.is_file());
    json(&mut op.command("recover"))?;
    assert_eq!(tenant.ledger_bytes()?, before);
    if matches!(mode, "early" | "late") {
        success(&mut command("confirm-activation"))?;
        assert_eq!(tenant.contact_state("carol")?, "LocallyActivated");
        assert_eq!(fs::read_to_string(&restarts)?.lines().count(), 2);
    } else {
        if mode == "unavailable" {
            for _ in 0..2 {
                refused(&mut command("confirm-activation"), "still recoverable")?;
                assert_eq!(tenant.ledger_bytes()?, before);
                assert_eq!(fs::read_to_string(&restarts)?.lines().count(), 2);
            }
        }
        let close = if mode == "intended" { "late" } else { "early" };
        success(command("rollback-activation").env("TEST_LOADER_MODE", close))?;
        assert!(restarts.with_file_name("closed").is_file());
        assert_eq!(tenant.contact_state("carol")?, "RolledBack");
        assert!(installed_field(tenant, "carol", "dm_chacha_public").is_err());
        let calls = if mode == "intended" { 2 } else { 4 };
        assert_eq!(fs::read_to_string(&restarts)?.lines().count(), calls);
    }
    assert!(!snapshot.exists());
    let settled = tenant.ledger()?;
    let carol = &settled.contacts["carol"];
    assert_eq!(carol.activation_deadline, 0);
    assert!(carol.rollback_tx_id.is_empty());
    json(&mut op.command("recover"))?;
    let ledger = tenant.ledger()?;
    if carol.state == "RolledBack" {
        // The synthetic Stage A offers use the driver's fixed historical
        // clock. Recovery on the helper's wall clock expires both reservations.
        assert!(!ledger.contacts.contains_key("carol"));
        for offer in [other.plan.a_offer, other.plan.b_offer] {
            assert_eq!(ledger.consumed_exchange_ids[offer].state, "Expired");
        }
    } else {
        assert_eq!(&ledger.contacts["carol"], carol);
    }
    assert_eq!(ledger.contacts["bob"], bob);
    assert_eq!(installed_field(tenant, "bob", "dm_chacha_public")?, bob_key);
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_shipped_helper_refuses_begin_without_reserving_the_tenant() -> DriverResult<()> {
    let pair = activated_pair("op-shipped")?;
    let op = Operator {
        tenant: &pair.a,
        init: "systemd",
    };
    let before = pair.a.ledger_bytes()?;
    let rollback = pair.a.dir.join("key-exchange/rollback");
    assert_eq!(json(&mut op.command("migration-ready"))?["status"], "ready");
    refused(
        op.verification("begin-verification")
            .env("TEST_HELPER", "release"),
        "live measurement is disabled",
    )?;
    // Check before recovery could remove an orphaned snapshot.
    assert_eq!(pair.a.ledger_bytes()?, before);
    assert!(fs::read_dir(rollback)?.next().is_none());
    json(&mut op.command("recover"))?;
    assert_eq!(pair.a.ledger_bytes()?, before);
    assert_eq!(json(&mut op.command("migration-ready"))?["status"], "ready");
    assert_eq!(
        json(&mut op.command("export-migration"))?["status"],
        "exported"
    );

    let other = install_unrelated_stage_a(&pair.a, "op-shipped")?;
    for verb in ["activate", "confirm-activation"] {
        success(op.command(verb).args(["--exchange-id", other.plan.a_offer]))?;
    }
    assert_eq!(pair.a.contact_state("carol")?, "LocallyActivated");
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_resumes_the_original_intent_and_measures_both_deliveries() -> DriverResult<()> {
    for init in ["systemd", "openrc"] {
        let pair = activated_pair(&format!("op-{init}"))?;
        let op = Operator {
            tenant: &pair.a,
            init,
        };
        let intent = json(&mut op.verification("begin-verification"))?;
        assert_eq!(json(&mut op.verification("resume-verification"))?, intent);
        let before = pair.a.ledger_bytes()?;
        refused(
            op.verification("confirm-verification")
                .env("TEST_HELPER", "release"),
            "live measurement is disabled",
        )?;
        refused(
            op.verification("confirm-verification")
                .env("TEST_DM_FAULT", "interrupt"),
            "fixture: interrupted after peer decryption",
        )?;
        op.recover_blocked(ExchangeState::LocallyActivated, &intent)?;
        assert_eq!(pair.a.ledger_bytes()?, before);
        assert_eq!(json(&mut op.verification("resume-verification"))?, intent);
        pair.a.assert_migration_blocked();
        let result = json(&mut op.verification("confirm-verification"))?;
        assert_eq!(result["outcome"], "peer-verified");
        assert_eq!(result["peer_fingerprint"], intent["peer_fingerprint"]);
        assert_eq!(
            pair.a.contact_state("bob")?,
            ExchangeState::PeerVerified.as_str()
        );
        assert_no_payload(&pair)?;
    }
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_records_real_decryption_failure_in_either_direction() -> DriverResult<()> {
    for fault in ["outbound", "inbound"] {
        let pair = activated_pair(&format!("op-{fault}"))?;
        install_unrelated_contact(&pair.a, &format!("op-{fault}"))?;
        let carol = pair.a.ledger()?.contacts["carol"].clone();
        let public = installed_field(&pair.a, "carol", "dm_chacha_public")?;
        let op = Operator {
            tenant: &pair.a,
            init: "systemd",
        };
        let intent = json(&mut op.verification("begin-verification"))?;
        let result = json(
            op.verification("confirm-verification")
                .env("TEST_DM_FAULT", fault),
        )?;
        assert_eq!(result["outcome"], "failed");
        op.recover_blocked(ExchangeState::VerificationFailed, &intent)?;
        op.retire_and_recover(&pair)?;
        assert_eq!(pair.a.ledger()?.contacts["carol"], carol);
        assert_eq!(
            installed_field(&pair.a, "carol", "dm_chacha_public")?,
            public
        );
        assert_no_payload(&pair)?;
    }
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_recovers_lost_begin_resume_and_verified_responses() -> DriverResult<()> {
    let pair = activated_pair("op-output")?;
    let op = Operator {
        tenant: &pair.a,
        init: "systemd",
    };
    lose_response(
        &mut op.verification("begin-verification"),
        "resume-verification",
    )?;
    json(&mut op.command("recover"))?;
    let ledger = pair.a.ledger()?;
    let contact = &ledger.contacts["bob"];
    assert!(!contact.rollback_tx_id.is_empty());
    let resumed = json(&mut op.verification("resume-verification"))?;
    assert_eq!(resumed["transaction_id"], contact.rollback_tx_id);
    assert_eq!(
        resumed["verification_deadline"],
        contact.activation_deadline
    );
    lose_response(
        &mut op.verification("resume-verification"),
        "resume-verification",
    )?;
    json(&mut op.command("recover"))?;
    refused(op.command("status").arg("bob"), "unfinished transaction")?;
    assert_eq!(json(&mut op.verification("resume-verification"))?, resumed);

    lose_response(&mut op.verification("confirm-verification"), "status")?;
    json(&mut op.command("recover"))?;
    let status = json(op.command("status").arg("bob"))?;
    assert_eq!(status["contacts"][0]["state"], "PeerVerified");
    assert_eq!(
        status["contacts"][0]["peer_fingerprint"],
        resumed["peer_fingerprint"]
    );
    assert_no_payload(&pair)
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_recovers_lost_failure_and_retirement_responses() -> DriverResult<()> {
    for (slug, state) in [
        ("op-lost-fail", ExchangeState::VerificationFailed),
        ("op-lost-late", ExchangeState::VerificationOverdue),
    ] {
        let pair = activated_pair(slug)?;
        let op = Operator {
            tenant: &pair.a,
            init: "openrc",
        };
        let intent = json(&mut op.verification("begin-verification"))?;
        let mut confirm = if state == ExchangeState::VerificationFailed {
            let mut cmd = op.verification("confirm-verification");
            cmd.env("TEST_DM_FAULT", "outbound");
            cmd
        } else {
            let deadline = intent["verification_deadline"]
                .as_i64()
                .ok_or("missing deadline")?;
            op.confirm_at(deadline, deadline + 1)
        };
        lose_response(&mut confirm, "status")?;
        op.recover_blocked(state, &intent)?;
        refused(op.command("status").arg("bob"), "unfinished transaction")?;
        refused(
            &mut op.verification("resume-verification"),
            "exchange state transition not allowed",
        )?;

        lose_response(&mut op.verification("retire-verification"), "restart")?;
        op.recover_retired(&pair)?;
        assert_no_payload(&pair)?;
    }
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_migrates_verified_contact_into_fresh_same_scope_and_restarts() -> DriverResult<()> {
    let pair = activated_pair("op-export")?;
    let source = Operator {
        tenant: &pair.a,
        init: "systemd",
    };
    let intent = json(&mut source.verification("begin-verification"))?;
    json(&mut source.verification("confirm-verification"))?;
    json(&mut source.command("recover"))?;
    let ledger = pair.a.ledger()?;
    let verified = &ledger.contacts["bob"];
    assert_eq!(verified.state, "PeerVerified");
    assert_eq!(verified.activation_deadline, 0);
    assert!(verified.rollback_tx_id.is_empty() && verified.rollback_contact_toml_hash.is_empty());
    assert_eq!(verified.peer_fingerprint, intent["peer_fingerprint"]);
    assert_eq!(
        json(&mut source.command("export-migration"))?["status"],
        "exported"
    );
    let manifest = pair.a.dir.join(MIGRATION_FILE);
    assert_eq!(manifest.metadata()?.permissions().mode() & 0o777, 0o600);
    // Keep the secret-bearing manifest on protected descriptors, out of the
    // operator output, argv, environment and any intermediate files.
    let validation = json(
        source
            .command("validate-migration")
            .args(["--in", "-"])
            .stdin(File::open(&manifest)?),
    )?;
    assert_eq!(validation["status"], "valid");
    assert_eq!(validation["scope_id"], pair.a.scope);
    assert_no_payload(&pair)?;

    let foreign = Operator {
        tenant: &pair.b,
        init: "openrc",
    };
    let before = pair.b.ledger_bytes()?;
    refused(
        foreign
            .command("stage-migration")
            .args(["--in", "-"])
            .stdin(File::open(&manifest)?),
        "tenant scope conflict",
    )?;
    assert_eq!(pair.b.ledger_bytes()?, before);
    assert_absent(&pair.b.dir, &[&pair.plan.a_keys.private])?;

    let fresh = Tenant::create_in_scope("stage-c-op-import-a", pair.a.scope.clone())?;
    let destination = Operator {
        tenant: &fresh,
        init: "openrc",
    };
    let staged = json(
        destination
            .command("stage-migration")
            .args(["--in", "-"])
            .stdin(File::open(&manifest)?),
    )?;
    assert_eq!(staged["status"], "staged");
    assert_eq!(
        json(&mut destination.command("import-migration"))?["status"],
        "imported"
    );

    // Restart the caller and key manager against only the destination tree.
    json(&mut destination.command("recover"))?;
    let status = json(destination.command("status").arg("bob"))?;
    let contacts = status["contacts"].as_array().ok_or("missing contacts")?;
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0]["name"], "bob");
    assert_eq!(contacts[0]["state"], "PeerVerified");
    assert_eq!(contacts[0]["peer_fingerprint"], verified.peer_fingerprint);
    assert_eq!(fresh.ledger()?, ledger);
    assert!(installed_field(&fresh, "bob", "my_dm_chacha_secret")? == pair.plan.a_keys.private);
    for directory in ["key-exchange/pending", "key-exchange/rollback"] {
        let path = fresh.dir.join(directory);
        assert!(!path.exists() || fs::read_dir(path)?.next().is_none());
    }
    assert_eq!(
        json(&mut destination.command("migration-ready"))?["status"],
        "ready"
    );
    assert_absent(
        &fresh.dir,
        &[
            &pair.plan.b_keys.private,
            "stage-c-request:",
            "stage-c-reply:",
        ],
    )?;
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_rejects_wrong_echo_and_invalid_times_then_accepts_the_original_deadline()
-> DriverResult<()> {
    let pair = activated_pair("op-retry")?;
    let op = Operator {
        tenant: &pair.a,
        init: "openrc",
    };
    let intent = json(&mut op.verification("begin-verification"))?;
    let opened = intent["opened_at"].as_i64().ok_or("missing opening time")?;
    let deadline = intent["verification_deadline"]
        .as_i64()
        .ok_or("missing deadline")?;
    let before = pair.a.ledger_bytes()?;
    let faulty = |fault: &str| {
        let mut cmd = op.verification("confirm-verification");
        cmd.env("TEST_DM_FAULT", fault);
        cmd
    };
    for mut invalid in [
        faulty("missing"),
        faulty("wrong-request"),
        faulty("wrong-echo"),
        op.confirm_at(opened - 1, opened),
        op.confirm_at(opened + MAX_CLOCK_SKEW_SECONDS + 1, opened),
        op.confirm_at(deadline + 1, deadline),
    ] {
        refused(&mut invalid, "round-trip attestation is invalid")?;
        op.recover_blocked(ExchangeState::LocallyActivated, &intent)?;
        assert_eq!(pair.a.ledger_bytes()?, before);
        assert_eq!(json(&mut op.verification("resume-verification"))?, intent);
    }
    let result = json(&mut op.confirm_at(deadline, deadline))?;
    assert_eq!(result["outcome"], "peer-verified");
    assert_eq!(pair.a.contact_state("bob")?, "PeerVerified");
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_recovers_overdue_until_explicit_retirement() -> DriverResult<()> {
    let pair = activated_pair("op-late")?;
    let op = Operator {
        tenant: &pair.a,
        init: "systemd",
    };
    let intent = json(&mut op.verification("begin-verification"))?;
    let deadline = intent["verification_deadline"]
        .as_i64()
        .ok_or("missing deadline")?;
    let result = json(&mut op.confirm_at(deadline, deadline + 1))?;
    assert_eq!(result["outcome"], "overdue");
    op.recover_blocked(ExchangeState::VerificationOverdue, &intent)?;
    op.retire_and_recover(&pair)
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_preserves_first_intent_in_both_activation_verification_orders() -> DriverResult<()> {
    for first in ["activation", "verification"] {
        let slug = format!("op-{first}");
        let pair = activated_pair(&slug)?;
        let other = install_unrelated_stage_a(&pair.a, &slug)?;
        let op = Operator {
            tenant: &pair.a,
            init: "systemd",
        };
        let activation = |verb| {
            let mut cmd = op.command(verb);
            cmd.args(["--exchange-id", other.plan.a_offer]);
            cmd
        };
        let begin = || op.verification("begin-verification");
        let (mut open, mut conflict, mut finish, contact, expected) = if first == "activation" {
            (
                activation("activate"),
                begin(),
                activation("confirm-activation"),
                "carol",
                "LocallyActivated",
            )
        } else {
            (
                begin(),
                activation("activate"),
                op.verification("confirm-verification"),
                "bob",
                "PeerVerified",
            )
        };
        success(&mut open)?;
        let before = pair.a.ledger_bytes()?;
        refused(&mut conflict, "exchange state transition not allowed")?;
        json(&mut op.command("recover"))?;
        assert_eq!(pair.a.ledger_bytes()?, before);
        assert_eq!(
            fs::read_dir(pair.a.dir.join("key-exchange/rollback"))?.count(),
            1
        );
        success(&mut finish)?;
        assert_eq!(pair.a.contact_state(contact)?, expected);
    }
    Ok(())
}
