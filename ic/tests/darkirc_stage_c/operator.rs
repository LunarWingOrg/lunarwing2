//! Exercise the CLI, both lock wrappers, release attestation and a fresh helper
//! process on each invocation. The private runner provides the accounts.

use std::fs::OpenOptions;
use std::process::{Command, Output};

use serde_json::Value;

use super::{
    DriverResult, ExchangeState, Pair, Tenant, activated_pair, assert_absent, require_sandbox,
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
        cmd
    }

    fn verification(&self, verb: &str) -> Command {
        let mut cmd = self.command(verb);
        cmd.args(["--contact", "bob", "--enable-stage-c", "--json"]);
        cmd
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

fn assert_no_payload(pair: &Pair) -> DriverResult<()> {
    for tenant in [&pair.a, &pair.b] {
        assert_absent(&tenant.dir, &["stage-c-request:", "stage-c-reply:"])?;
    }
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
        success(&mut op.command("recover"))?;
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
        let op = Operator {
            tenant: &pair.a,
            init: "systemd",
        };
        json(&mut op.verification("begin-verification"))?;
        let result = json(
            op.verification("confirm-verification")
                .env("TEST_DM_FAULT", fault),
        )?;
        assert_eq!(result["outcome"], "failed");
        success(&mut op.command("recover"))?;
        assert_eq!(
            pair.a.contact_state("bob")?,
            ExchangeState::VerificationFailed.as_str()
        );
        pair.a.assert_migration_blocked();
        let retired = json(&mut op.verification("retire-verification"))?;
        assert_eq!(retired["outcome"], "retired");
        assert_no_payload(&pair)?;
    }
    Ok(())
}

#[test]
#[ignore = "needs the disposable /home namespace from darkirc-stage-c-roundtrip.sh"]
fn operator_can_resume_after_begin_commits_but_output_fails() -> DriverResult<()> {
    let pair = activated_pair("op-output")?;
    let op = Operator {
        tenant: &pair.a,
        init: "systemd",
    };
    let full = OpenOptions::new().write(true).open("/dev/full")?;
    refused(
        op.verification("begin-verification").stdout(full),
        "resume-verification",
    )?;
    let ledger = pair.a.ledger()?;
    let contact = &ledger.contacts["bob"];
    assert!(!contact.rollback_tx_id.is_empty());
    let resumed = json(&mut op.verification("resume-verification"))?;
    assert_eq!(resumed["transaction_id"], contact.rollback_tx_id);
    assert_eq!(
        resumed["verification_deadline"],
        contact.activation_deadline
    );
    Ok(())
}
