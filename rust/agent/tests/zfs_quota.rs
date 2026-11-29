//! Agent-side per-user/per-group quotas (FR-QUO): argv shape, numeric ids only
//! and `userspace`/`groupspace` parsing.

mod common;

use common::{FakeHost, FakeRunner};
use naslos_agent::zfs::quota::{quota_property_value, QuotaKind};
use naslos_agent::zfs::ZfsClient;
use std::sync::Arc;

fn client(host: &FakeHost, runner: Arc<FakeRunner>) -> ZfsClient {
    ZfsClient::new(runner, host.root.clone())
}

#[tokio::test]
async fn setting_a_user_quota_is_one_property_argv_element() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let argv = runner.argv();
    let c = client(&host, runner);

    c.set_quota("tank/media", QuotaKind::User, 1001, 10 * 1024 * 1024 * 1024)
        .await
        .expect("set quota");

    let all = argv.lock().unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(
        all[0],
        vec![
            "set".to_string(),
            "userquota@1001=10737418240".to_string(),
            "tank/media".to_string(),
        ],
        "the property must be ONE argv element and the dataset another"
    );
}

#[tokio::test]
async fn setting_a_group_quota_uses_groupquota() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);

    c.set_quota("tank/media/photos", QuotaKind::Group, 20000, 2048)
        .await
        .expect("set quota");
    let all = calls.lock().unwrap();
    assert_eq!(
        all[0],
        "/usr/local/sbin/zfs set groupquota@20000=2048 tank/media/photos"
    );
}

#[tokio::test]
async fn clearing_a_quota_sets_none() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);

    c.clear_quota("tank/media", QuotaKind::User, 1001)
        .await
        .expect("clear quota");
    let all = calls.lock().unwrap();
    assert_eq!(
        all[0],
        "/usr/local/sbin/zfs set userquota@1001=none tank/media"
    );
}

#[tokio::test]
async fn quota_operations_refuse_root_and_system_ids_without_a_command() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);

    assert!(c
        .set_quota("tank/media", QuotaKind::User, 0, 1024)
        .await
        .is_err());
    assert!(c
        .set_quota("tank/media", QuotaKind::User, 999, 1024)
        .await
        .is_err());
    assert!(c
        .clear_quota("tank/media", QuotaKind::Group, 0)
        .await
        .is_err());
    assert!(calls.lock().unwrap().is_empty(), "no zfs command may run");
}

#[tokio::test]
async fn quota_operations_refuse_an_invalid_dataset_name() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[]));
    let calls = runner.calls();
    let c = client(&host, runner);

    for bad in ["media", "/tank/media", "tank/x@snap", "tank/../etc"] {
        assert!(
            c.set_quota(bad, QuotaKind::User, 1001, 10).await.is_err(),
            "{bad} must be refused"
        );
    }
    assert!(calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn reading_quotas_runs_userspace_then_groupspace() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "POSIX\t1001\t1610612736\t10737418240\n",
        "POSIX\t20000\t1024\t-\n",
    ]));
    let calls = runner.calls();
    let c = client(&host, runner);

    let (users, groups) = c.all_quotas("tank/media").await.expect("quotas");
    assert_eq!(users.len(), 1);
    assert_eq!(users[0].id, 1001);
    assert_eq!(users[0].used_bytes, 1_610_612_736);
    assert_eq!(users[0].quota_bytes, Some(10_737_418_240));
    assert_eq!(groups[0].id, 20000);
    assert_eq!(groups[0].quota_bytes, None);

    let all = calls.lock().unwrap();
    assert_eq!(
        all[0],
        "/usr/local/sbin/zfs userspace -Hp -n -o type,name,used,quota tank/media"
    );
    assert_eq!(
        all[1],
        "/usr/local/sbin/zfs groupspace -Hp -n -o type,name,used,quota tank/media"
    );
}

#[tokio::test]
async fn a_missing_dataset_is_a_validation_error() {
    let host = FakeHost::new();
    let runner = Arc::new(FakeRunner::new(&[
        "ERR:cannot open 'tank/nope': dataset does not exist",
    ]));
    let c = client(&host, runner);

    let err = c.quotas("tank/nope", QuotaKind::User).await.unwrap_err();
    assert!(err.is_validation(), "{err:?}");
}

#[test]
fn quota_property_builder_is_pure() {
    assert_eq!(
        quota_property_value(QuotaKind::User, 1001, Some(1)),
        "userquota@1001=1"
    );
    assert_eq!(
        quota_property_value(QuotaKind::Group, 20000, None),
        "groupquota@20000=none"
    );
}
