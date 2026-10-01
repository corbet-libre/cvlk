use super::*;

#[tokio::test]
async fn real_info_config_timeout_and_acl_failures() {
    let client = redis::Client::open(std::env::var("VALKEY_URL").unwrap()).unwrap();
    let mut admin = client.get_multiplexed_async_connection().await.unwrap();
    let connection = client.get_multiplexed_async_connection().await.unwrap();
    let network = RedisNetwork::new(connection, Duration::from_millis(10)).unwrap();
    let info: String = redis::cmd("INFO")
        .arg("server")
        .arg("memory")
        .query_async(&mut admin)
        .await
        .unwrap();
    assert!(validate_info(&info.replace("server_mode:standalone", "server_mode:cluster")).is_err());
    assert!(validate_info(&info.replace("server_mode:standalone", "server_mode:unknown")).is_err());
    let valid = validate_info(&info).unwrap();
    assert_eq!(valid.len(), 40);
    assert!(validate_info(&info.replace("run_id:", "run_xx:")).is_err());
    assert!(validate_info(&info.replace(&valid, "short")).is_err());
    assert!(validate_info(&info.replace(&valid, &"z".repeat(40))).is_err());
    assert!(
        validate_info(&info.replace(
            "maxmemory_policy:noeviction",
            "maxmemory_policy:allkeys-lru"
        ))
        .is_err()
    );
    assert_eq!(
        network.config("nonexistent-test-setting").await,
        Err(Error::Unavailable)
    );
    for mode in 0..3 {
        redis::cmd("CLIENT")
            .arg("PAUSE")
            .arg(150)
            .arg("ALL")
            .query_async::<()>(&mut admin)
            .await
            .unwrap();
        match mode {
            0 => assert!(matches!(network.health().await, Err(Error::Unavailable))),
            1 => assert_eq!(network.config("save").await, Err(Error::Unavailable)),
            _ => assert_eq!(
                network.invoke("return 'read-only'", "unused", "{}").await,
                Err(Error::Unavailable)
            ),
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    redis::cmd("ACL")
        .arg("SETUSER")
        .arg("no-info")
        .arg("on")
        .arg("nopass")
        .arg("~*")
        .arg("+@all")
        .arg("-info")
        .query_async::<()>(&mut admin)
        .await
        .unwrap();
    let mut limited = client.get_multiplexed_async_connection().await.unwrap();
    redis::cmd("AUTH")
        .arg("no-info")
        .arg("")
        .query_async::<()>(&mut limited)
        .await
        .unwrap();
    let limited = RedisNetwork::new(limited, Duration::from_secs(5)).unwrap();
    assert!(matches!(limited.health().await, Err(Error::Unavailable)));
    assert_eq!(
        network
            .invoke(
                "return redis.call('NONEXISTENT_TEST_COMMAND')",
                "unused",
                "{}"
            )
            .await,
        Err(Error::Unavailable)
    );
}
