"""验证 scripts/runtime.py 的多平台目标配置与 SHA-256 锁定。"""

from __future__ import annotations

from typing import TYPE_CHECKING

import runtime

if TYPE_CHECKING:
    from pathlib import Path

SHA256_HEX_LEN = 64


def test_apply_solen_quickjs_hardening_patches_utf8_and_sandbox_anchors(tmp_path: Path) -> None:
    (tmp_path / "quickjs-libc.c").write_text(
        "uint8_t *js_load_file(JSContext *ctx, size_t *pbuf_len, const char *filename)\n"
        "{\n"
        '    f = fopen(filename, "rb");\n'
        "}\n"
        "JSModuleDef *js_module_loader(JSContext *ctx, const char *module_name,\n"
        "                              void *opaque, JSValueConst attributes)\n"
        "{\n"
        "    if (js__has_suffix(module_name, QJS_NATIVE_MODULE_SUFFIX))\n"
        "        return js_module_loader_so(ctx, module_name);\n"
        "    return js_module_load(ctx, module_name, opaque, attributes, js_load_file);\n"
        "}\n"
        "        /* execute the pending jobs */\n"
        "        for(;;) {\n",
        encoding="utf-8",
    )
    (tmp_path / "qjs.c").write_text(
        '#define PROG_NAME "qjs"\n'
        "int main(int argc, char **argv)\n"
        "{\n"
        "    /* save for later */\n"
        "    qjs__argc = argc;\n"
        "    qjs__argv = argv;\n"
        '            if (!strcmp(longopt, "stack-size")) {\n'
        "    js_std_set_worker_new_context_func(JS_NewCustomContext);\n"
        "    JS_SetModuleLoaderFunc2(rt, NULL, js_module_loader, js_module_check_attributes, NULL);\n"
        "        for(i = 0; i < include_count; i++) {\n"
        "            if (eval_file(ctx, include_list[i], 0))\n"
        "                goto fail;\n"
        "        }\n",
        encoding="utf-8",
    )
    (tmp_path / "CMakeLists.txt").write_text(
        "if (NOT WIN32)\n    set_target_properties(qjs_exe PROPERTIES ENABLE_EXPORTS TRUE)\nendif()\n",
        encoding="utf-8",
    )
    runtime.apply_solen_quickjs_hardening(tmp_path)

    assert "_wfopen(wpath" in (tmp_path / "quickjs-libc.c").read_text(encoding="utf-8")
    qjs_patched = (tmp_path / "qjs.c").read_text(encoding="utf-8")
    assert "solen_qjs_init_utf8_argv(&argc, &argv);" in qjs_patched
    assert "CommandLineToArgvW(GetCommandLineW()" in qjs_patched
    cmake_patched = (tmp_path / "CMakeLists.txt").read_text(encoding="utf-8")
    assert "target_sources(qjs_exe PRIVATE solen-utf8.manifest)" in cmake_patched
    assert "target_link_libraries(qjs_exe PRIVATE shell32)" in cmake_patched
    manifest_xml = (tmp_path / "solen-utf8.manifest").read_text(encoding="utf-8")
    assert "<activeCodePage" in manifest_xml
    assert ">UTF-8</activeCodePage>" in manifest_xml


def test_runtime_targets_cover_all_five_release_platforms() -> None:
    expected = {
        "aarch64-apple-darwin",
        "aarch64-pc-windows-msvc",
        "aarch64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
        "x86_64-unknown-linux-gnu",
    }
    assert set(runtime.TARGETS) == expected
    for triple, target in runtime.TARGETS.items():
        assert len(target.python_sha256) == SHA256_HEX_LEN, f"{triple} python_sha256 长度无效"
        assert all(c in "0123456789abcdef" for c in target.python_sha256)
        assert len(target.quickjs_sha256) == SHA256_HEX_LEN, f"{triple} quickjs_sha256 长度无效"
        assert all(c in "0123456789abcdef" for c in target.quickjs_sha256)
        assert target.quickjs_asset is None
        assert target.quickjs_sha256 == runtime.QUICKJS_SOURCE_SHA256
