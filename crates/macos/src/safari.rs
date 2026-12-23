//! Safari Web Extension 宿主集成辅助：通过 `SafariServices.framework` 打开「Safari → 设置 → 扩展」引导用户启用内置扩展。

use objc2::msg_send;
use objc2::runtime::{AnyClass, AnyObject};
use objc2_foundation::NSString;

/// 内置于 `Solen.app/Contents/PlugIns/SolenSafariExtension.appex` 的扩展 Bundle Identifier。
pub const SAFARI_EXTENSION_BUNDLE_ID: &str = "io.github.solen-app.solen.safari-extension";

/// 调用 `[SFSafariApplication showPreferencesForExtensionWithIdentifier:completionHandler:]` 打开 Safari 扩展设置面板。
pub fn open_safari_extension_preferences() -> Result<(), String> {
    let cls = AnyClass::get(c"SFSafariApplication")
        .ok_or_else(|| "当前系统未加载 SafariServices 框架".to_owned())?;
    let identifier = NSString::from_str(SAFARI_EXTENSION_BUNDLE_ID);
    let completion: *mut AnyObject = std::ptr::null_mut();
    // SAFETY: `SFSafariApplication` 已由 `build.rs` 静态链接的 `SafariServices.framework` 注册；
    // `+showPreferencesForExtensionWithIdentifier:completionHandler:` 接受非空 `NSString*` 与可空 block 指针，
    // 传入 `nil` 完成回调符合官方头文件 `_Nullable` 签名且不持有跨线程生命周期。
    let () = unsafe {
        msg_send![
            cls,
            showPreferencesForExtensionWithIdentifier: &*identifier,
            completionHandler: completion
        ]
    };
    Ok(())
}
