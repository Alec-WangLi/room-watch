use rw_aux::autostart::*;

/// 只在测试键 `HKCU\Software\room-watch-autostart-test` 上做增/删/查，结束清理；
/// 不触碰真实 Run 键。
#[test]
fn registry_crud_on_test_key_and_cleans_up() {
    let key = r"Software\room-watch-autostart-test";
    let value = "room-watch-test";
    // 预清理
    let _ = disable(key, value);
    let _ = delete_key(key);

    assert!(query(key, value).unwrap().is_none());
    let st0 = status(key, value).unwrap();
    assert!(!st0.enabled);
    assert_eq!(st0.key, r"HKCU\Software\room-watch-autostart-test");
    assert_eq!(st0.value_name, value);

    let cmd1 = r#""C:\Program Files\rw\rw-agent-cli.exe" start"#;
    enable(key, value, cmd1).unwrap();
    let st1 = status(key, value).unwrap();
    assert!(st1.enabled);
    assert_eq!(st1.command.as_deref(), Some(cmd1));
    assert_eq!(query(key, value).unwrap().as_deref(), Some(cmd1));

    // 覆盖写
    let cmd2 = r#""C:\rw\rw-agent-cli.exe" start"#;
    enable(key, value, cmd2).unwrap();
    assert_eq!(query(key, value).unwrap().as_deref(), Some(cmd2));

    // 删除
    assert!(disable(key, value).unwrap());
    assert!(query(key, value).unwrap().is_none());
    assert!(!disable(key, value).unwrap(), "重复删除返回 false");

    // 清理空测试键
    let _ = delete_key(key);
    assert!(!status(key, value).unwrap().enabled);
}

#[test]
fn enable_rejects_empty_command() {
    let key = r"Software\room-watch-autostart-test";
    assert!(enable(key, "x", "   ").is_err());
    assert!(query(key, "x").unwrap().is_none());
}
