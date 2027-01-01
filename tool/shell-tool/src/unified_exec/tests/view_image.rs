use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use proteus_contracts::domain::{ToolContent, ToolResult};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

fn invoke(cwd: &Path, args: Value) -> ToolResult {
    let call = json!({"id":"picture", "name":"exec_command", "args":args});
    let context = serde_json::to_string(&invocation_context(cwd)).unwrap();
    let reply = with_host(Arc::new(AtomicBool::new(false)), |host| {
        exec_command_impl(&call.to_string(), &context, None, host)
    })
    .unwrap();
    serde_json::from_str(&reply).unwrap()
}

#[test]
fn view_is_explicit_not_a_marker_in_stdout_or_a_shell_prefix() {
    for command in [
        "view-image-alt x",
        "printf view-image",
        "echo x; view-image x",
        "./view-image",
    ] {
        assert_eq!(image::request(command), None);
    }
    assert_eq!(image::request(" view-image\t'a b' "), Some("'a b'"));
    let root = tempfile::tempdir().unwrap();
    let text = invoke(
        root.path(),
        json!({"cmd":"printf 'view-image /etc/example.png'", "with_escalated_permissions":true}),
    );
    assert!(text.content.is_empty() && text.output.contains("view-image /etc/example.png"));
    let escalated = invoke(
        root.path(),
        json!({"cmd":"view-image a.png","with_escalated_permissions":true}),
    );
    assert!(!escalated.ok && escalated.content.is_empty());
}

#[test]
fn sandbox_returns_only_cropped_pixels_and_rejects_untrusted_paths() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path();
    if SandboxPolicy::detect(cwd.to_str().unwrap())
        .select(false, false)
        .is_err()
        || !Command::new("/usr/bin/python3")
            .args(["-IB", "-c", "from PIL import Image"])
            .status()
            .is_ok_and(|s| s.success())
    {
        eprintln!("view-image test needs bwrap and system Pillow");
        return;
    }
    let sub = cwd.join("sub");
    fs::create_dir(&sub).unwrap();
    let file = sub.join("фото 1.png");
    let fixture = r#"
import sys
from PIL import Image, PngImagePlugin
info = PngImagePlugin.PngInfo()
info.add_text('Comment', 'discard-me')
Image.new('RGB', (640, 320), 'red').save(sys.argv[1], pnginfo=info)
"#;
    assert!(
        Command::new("/usr/bin/python3")
            .args(["-IB", "-c", fixture])
            .arg(&file)
            .status()
            .unwrap()
            .success()
    );
    symlink("фото 1.png", sub.join("link.png")).unwrap();
    symlink("sub", cwd.join("alias")).unwrap();
    fs::write(sub.join("text.png"), b"not an image").unwrap();
    let result = invoke(
        cwd,
        json!({"cmd":"view-image --crop 10 20 100 75 'фото 1.png'", "workdir":"sub", "max_output_tokens":1}),
    );
    assert!(result.ok, "{}", result.text_or_status());
    assert_eq!(result.metadata["sandbox"], "bwrap");
    assert!(result.metadata["session_id"].is_null());
    assert!(result.output.contains("100x75") && result.output.len() < 128);
    let [ToolContent::Image { mime_type, data }] = result.content.as_slice() else {
        panic!("expected exactly one image")
    };
    assert_eq!(mime_type, "image/png");
    let png = STANDARD.decode(data).unwrap();
    assert_eq!(&png[16..24], &[0, 0, 0, 100, 0, 0, 0, 75]);
    assert!(!png.windows(10).any(|s| s == b"discard-me"));
    let scaled = invoke(
        cwd,
        json!({"cmd":"view-image 'sub/фото 1.png' --max-edge 128"}),
    );
    assert!(scaled.output.contains("128x64"));
    for args in [
        "sub/link.png",
        "'alias/фото 1.png'",
        "'sub/../sub/фото 1.png'",
        "sub/text.png",
        "/etc/hosts",
        "'sub/фото 1.png' --crop 1 2 640 24",
        "sub/text.png; touch side-effect",
        "'sub/фото 1.png' --max-edge 4096",
    ] {
        let result = invoke(cwd, json!({"cmd":format!("view-image {args}")}));
        assert!(!result.ok && result.content.is_empty(), "{args}");
    }
    assert!(!cwd.join("side-effect").exists());
}
