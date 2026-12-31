"""随应用带的运行时：python-build-standalone 的 Python（install_only_stripped）与 QuickJS-NG。

下载并按 SHA-256 核对，裁掉 yt-dlp 用不上的部分（Tcl/Tk、头文件、Windows 上的测试扩展模块、idle、只给嵌入用的
libpython 动态库，与链了 Berkeley DB、按 Sleepycat 许可证分发的 `_dbm`），在本机跑一遍确认能用；Python 打成 tar（条目
按名字排序、时间与属主归零，同样的输入得到同样的字节）经 zstd 压缩，与 QuickJS-NG 一起放进
third_party/runtime/dist/，桌面应用的 build.rs 把它们编进程序。

只备本机（rustc 的 host）这个目标：应用在各平台上各自构建。dist 里另有 bundle.env（目标、各项的 id、可执行文件与
Python 的 ABI，给 build.rs）与本脚本的副本 .solen-runtime（`--present` 与 build.rs 据此判断 dist 是不是这份脚本备的）。
裁剪的每一条都要在本目标上匹配到东西，匹配不到（换了版本、包的结构变了）即失败：许可证要求裁掉的（`_dbm`）不能
悄悄留下。下载放在 third_party/runtime/build/，核对过的留着复用。随带的许可证原文在
third_party/runtime/licenses/（换版本时一并核对）。
"""

import hashlib
import io
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.request
from pathlib import Path
from typing import NamedTuple

import zstandard

ROOT = Path(__file__).resolve().parent.parent
BUILD = ROOT / "third_party/runtime/build"
DIST = ROOT / "third_party/runtime/dist"
MARKER = DIST / ".solen-runtime"

# python-build-standalone 的发布（2026-11-10）与其中的 CPython 版本
PYTHON_RELEASE = "20261110"
PYTHON_VERSION = "3.13.18"
# QuickJS-NG 的版本（2026-11-01）
QUICKJS_VERSION = "0.18.0"
# CPython 的大小版本，进标准库的路径与 ABI
PYTHON_MINOR = ".".join(PYTHON_VERSION.split(".")[:2])
# 压缩级别：再高（20 以上）要更大的解压窗口，省下的不到 1%
ZSTD_LEVEL = 19
# 下载失败时最多试几次（GitHub 的下载偶尔断）
ATTEMPTS = 5


class Target(NamedTuple):
    """一个发布平台：Python 与 QuickJS-NG 的包（文件名与 SHA-256）、解开后的可执行文件、要裁掉的。"""

    python_sha256: str
    # 解开后的解释器，相对于包的根，以 / 分隔
    python_executable: str
    # 标准库所在的目录，相对于包的根
    stdlib: str
    # 要裁掉的，相对于包的根；可带通配符（Path.glob 的写法）
    trimmed: tuple[str, ...]
    # QuickJS-NG 预编译资产名；None 表示从官方锁定版本源码包原地编译（如 Windows ARM64）
    quickjs_asset: str | None
    quickjs_sha256: str
    # QuickJS-NG 在 dist 与组件目录里的文件名
    quickjs_file: str


# QuickJS-NG 官方源码包 SHA-256（无上游预编译二进制的平台用 CMake + MSVC 原生构建）
QUICKJS_SOURCE_SHA256 = "28bcd89aa3683fd2a946537e5ce3f11cc46b5cbf3383c7561aaef3df5ff9f1dd"

# Windows 平台都裁掉的：头文件、开发库、脚本、Tcl/Tk 与测试扩展模块
WINDOWS_TRIMMED = (
    "python/include",
    "python/libs",
    "python/Scripts",
    "python/tcl",
    "python/pythonw.exe",
    "python/DLLs/_tkinter.pyd",
    "python/DLLs/tcl86t.dll",
    "python/DLLs/tk86t.dll",
    # 只有 _tkinter 链它（PYTHON.json）；zlib 模块编在 python313.dll 里
    "python/DLLs/zlib1.dll",
    "python/DLLs/_test*.pyd",
    "python/DLLs/_ctypes_test.pyd",
)


# 各平台都裁掉的标准库部分（相对于标准库目录）：图形界面、开发工具、交互式命令行
STDLIB_TRIMMED = (
    "tkinter",
    "idlelib",
    "ensurepip",
    "pydoc_data",
    "turtledemo",
    "turtle.py",
    "_pyrepl",
)
# macOS 与 Linux 都裁掉的：头文件、文档、pkg-config、Tcl/Tk、idle 与 pydoc 等脚本、只给嵌入用的 libpython（解释器是
# 静态链接的）、构建配置、Tcl/Tk 与 Berkeley DB 的扩展模块
UNIX_TRIMMED = (
    "python/include",
    "python/share",
    "python/lib/pkgconfig",
    "python/lib/libpython3*",
    "python/lib/libtcl*",
    "python/lib/tcl*",
    "python/lib/tk*",
    "python/lib/itcl*",
    "python/lib/thread*",
    "python/bin/idle*",
    "python/bin/pydoc*",
    "python/bin/pip*",
    "python/bin/*-config",
    f"python/lib/python{PYTHON_MINOR}/config-*",
    f"python/lib/python{PYTHON_MINOR}/lib-dynload/_tkinter*",
    f"python/lib/python{PYTHON_MINOR}/lib-dynload/_dbm*",
)

TARGETS = {
    "aarch64-apple-darwin": Target(
        python_sha256="7a2384641584ab9984221fcb0fc9265df465922af71be71410529e2a9c3f0540",
        python_executable="python/bin/python3",
        stdlib=f"python/lib/python{PYTHON_MINOR}",
        trimmed=UNIX_TRIMMED,
        quickjs_asset=None,
        quickjs_sha256=QUICKJS_SOURCE_SHA256,
        quickjs_file="qjs",
    ),
    "x86_64-unknown-linux-gnu": Target(
        python_sha256="f2d2199eb25880e07863b391cf7124e7ffa1338b0d65600dfcec117c4223a7fb",
        python_executable="python/bin/python3",
        stdlib=f"python/lib/python{PYTHON_MINOR}",
        trimmed=UNIX_TRIMMED,
        quickjs_asset=None,
        quickjs_sha256=QUICKJS_SOURCE_SHA256,
        quickjs_file="qjs",
    ),
    "aarch64-unknown-linux-gnu": Target(
        python_sha256="55c00325f7c1fddf325dfc621aabdfbbac4dc54adda224af88ec411dc12db239",
        python_executable="python/bin/python3",
        stdlib=f"python/lib/python{PYTHON_MINOR}",
        trimmed=UNIX_TRIMMED,
        quickjs_asset=None,
        quickjs_sha256=QUICKJS_SOURCE_SHA256,
        quickjs_file="qjs",
    ),
    # python.exe 要 python313.dll；python3.dll 给按稳定 ABI 编译的扩展模块（curl_cffi 等）用，都留着
    "x86_64-pc-windows-msvc": Target(
        python_sha256="2e0fed09d48989f64c9305da9ff2d37a41c0d13ab2aa6283405b2b620dfbf805",
        python_executable="python/python.exe",
        stdlib="python/Lib",
        trimmed=WINDOWS_TRIMMED,
        quickjs_asset=None,
        quickjs_sha256=QUICKJS_SOURCE_SHA256,
        quickjs_file="qjs.exe",
    ),
    # 全平台统一从锁定 SHA-256 的 QuickJS-NG 官方源码编译受控宿主二进制（物理裁除原生动态库加载与特权模块逃逸）
    "aarch64-pc-windows-msvc": Target(
        python_sha256="0a8840071810ddb8565256cd406b466d4e9dc6dc523395a5477880dbc4f67eb3",
        python_executable="python/python.exe",
        stdlib="python/Lib",
        trimmed=WINDOWS_TRIMMED,
        quickjs_asset=None,
        quickjs_sha256=QUICKJS_SOURCE_SHA256,
        quickjs_file="qjs.exe",
    ),
}

# 裁过的 Python 要能做的：解析与下载用到的模块（TLS、压缩、数据库、ctypes 等）与挑 wheel 用的 pip；裁掉的 _dbm 与
# _tkinter 导入不了
SMOKE = (
    "import bz2, ctypes, decimal, hashlib, json, lzma, sqlite3, ssl, uuid, zlib, xml.parsers.expat;"
    "import pip._vendor.packaging.tags, importlib.util;"
    "left = [name for name in ('_dbm', '_tkinter') if importlib.util.find_spec(name)];"
    "print('left: ' + ', '.join(left) if left else 'ok')"
)


def host() -> str:
    """取 rustc 的 host 目标。"""
    output = subprocess.run(["rustc", "-vV"], stdout=subprocess.PIPE, encoding="utf-8", check=True).stdout
    for line in output.splitlines():
        if line.startswith("host: "):
            return line.removeprefix("host: ")
    message = "rustc -vV 里没有 host"
    raise RuntimeError(message)


def sha256(data: bytes) -> str:
    """算出 `data` 的 SHA-256，小写十六进制。"""
    return hashlib.sha256(data).hexdigest()


def download(url: str) -> bytes:
    """取 `url` 的内容，断了重来，至多 `ATTEMPTS` 次；都没成时抛最后一次的错误。"""
    request = urllib.request.Request(url, headers={"User-Agent": "solen-build"})
    for attempt in range(1, ATTEMPTS):
        try:
            with urllib.request.urlopen(request, timeout=120) as response:
                return bytes(response.read())
        except OSError:
            time.sleep(attempt * 2)
    with urllib.request.urlopen(request, timeout=120) as response:
        return bytes(response.read())


def fetch(url: str, expected: str, path: Path) -> bytes:
    """下载 `url` 到 `path`，内容的 SHA-256 须为 `expected`；`path` 上已有且对得上时直接用。对不上时失败。"""
    if path.exists():
        data = path.read_bytes()
        if sha256(data) == expected:
            return data
    data = download(url)
    actual = sha256(data)
    if actual != expected:
        message = f"{url} 的 SHA-256 是 {actual}，锁定的是 {expected}"
        raise RuntimeError(message)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return data


def trim(root: Path, target: Target) -> None:
    """在解开的 Python（`root` 下有 python/）里删掉 `target` 要裁掉的与各处的 __pycache__；哪一条都没匹配到时失败。"""
    patterns = [*target.trimmed, *(f"{target.stdlib}/{name}" for name in STDLIB_TRIMMED)]
    unmatched = [pattern for pattern in patterns if not any(root.glob(pattern))]
    if unmatched:
        message = f"裁剪的这几条在包里没有匹配到（版本或包的结构变了）：{', '.join(unmatched)}"
        raise RuntimeError(message)
    for pattern in patterns:
        for path in root.glob(pattern):
            if path.is_dir() and not path.is_symlink():
                shutil.rmtree(path)
            else:
                path.unlink()
    for cache in sorted(root.rglob("__pycache__"), reverse=True):
        shutil.rmtree(cache)


def pack(root: Path) -> bytes:
    """把 `root` 下的 python/ 打成 tar：条目按名字排序，时间、属主归零，保留权限与符号链接。"""
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w", format=tarfile.PAX_FORMAT) as tar:
        for path in sorted([root / "python", *(root / "python").rglob("*")]):
            info = tar.gettarinfo(path, arcname=path.relative_to(root).as_posix())
            info.mtime = 0
            info.uid = info.gid = 0
            info.uname = info.gname = ""
            if info.isfile():
                with path.open("rb") as file:
                    tar.addfile(info, file)
            else:
                tar.addfile(info)
    return buffer.getvalue()


def smoke(command: list[str], expected: str) -> None:
    """运行 `command`，标准输出须为 `expected`（去掉首尾空白）。"""
    output = subprocess.run(command, stdout=subprocess.PIPE, encoding="utf-8", check=True).stdout
    if output.strip() != expected:
        message = f"{command[0]} 输出 {output.strip()!r}，要的是 {expected!r}"
        raise RuntimeError(message)


def present(triple: str) -> bool:
    """`triple` 用得上的 dist 已备好：不是发布的平台（没有随带的运行时，不用备），或 dist 是这份脚本为它备的。"""
    if triple not in TARGETS:
        return True
    env = DIST / "bundle.env"
    return (
        MARKER.exists()
        and MARKER.read_bytes() == Path(__file__).read_bytes()
        and env.exists()
        and f"TARGET={triple}" in env.read_text(encoding="utf-8").splitlines()
    )


SOLEN_QJS_UTF8_MANIFEST = """<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly manifestVersion="1.0" xmlns="urn:schemas-microsoft-com:asm.v1">
  <application>
    <windowsSettings>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
    </windowsSettings>
  </application>
</assembly>
"""

SOLEN_QJS_SECURITY_HEADER = """
/* === Solen Controlled QuickJS-NG Host Lockdown === */
#if defined(_WIN32)
#include <windows.h>
#include <shellapi.h>
#else
#include <limits.h>
#include <time.h>
#endif

#if defined(_WIN32)
static void solen_qjs_init_utf8_argv(int *pargc, char ***pargv) {
    int w_argc = 0;
    LPWSTR *w_argv = CommandLineToArgvW(GetCommandLineW(), &w_argc);
    if (!w_argv || w_argc <= 0) {
        fprintf(stderr, "qjs: failed to read UTF-16 command line\\n");
        exit(1);
    }
    char **u8_argv = (char **)calloc((size_t)w_argc + 1, sizeof(char *));
    if (!u8_argv) {
        LocalFree(w_argv);
        fprintf(stderr, "qjs: out of memory allocating UTF-8 argv\\n");
        exit(1);
    }
    for (int i = 0; i < w_argc; i++) {
        int need = WideCharToMultiByte(CP_UTF8, 0, w_argv[i], -1, NULL, 0, NULL, NULL);
        if (need <= 0) {
            LocalFree(w_argv);
            fprintf(stderr, "qjs: failed to convert argument %d to UTF-8\\n", i);
            exit(1);
        }
        u8_argv[i] = (char *)malloc((size_t)need);
        if (!u8_argv[i]) {
            LocalFree(w_argv);
            fprintf(stderr, "qjs: out of memory allocating UTF-8 argument %d\\n", i);
            exit(1);
        }
        if (WideCharToMultiByte(CP_UTF8, 0, w_argv[i], -1, u8_argv[i], need, NULL, NULL) <= 0) {
            LocalFree(w_argv);
            fprintf(stderr, "qjs: failed to encode argument %d as UTF-8\\n", i);
            exit(1);
        }
    }
    u8_argv[w_argc] = NULL;
    LocalFree(w_argv);
    *pargc = w_argc;
    *pargv = u8_argv;
}
#endif

int solen_qjs_locked = 0;
char solen_qjs_plugin_root[4096] = {0};
static int64_t solen_qjs_turn_deadline_ms = 0;
#define SOLEN_QJS_TURN_TIMEOUT_MS 15000

static int64_t solen_qjs_now_ms(void) {
#if defined(_WIN32)
    return (int64_t)GetTickCount64();
#else
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (int64_t)ts.tv_sec * 1000 + (int64_t)(ts.tv_nsec / 1000000);
#endif
}

void solen_qjs_refresh_turn_deadline(void) {
    if (solen_qjs_locked) {
        solen_qjs_turn_deadline_ms = solen_qjs_now_ms() + SOLEN_QJS_TURN_TIMEOUT_MS;
    }
}

static int solen_qjs_interrupt_handler(JSContext *ctx, void *opaque) {
    (void)ctx;
    (void)opaque;
    if (solen_qjs_locked && solen_qjs_turn_deadline_ms > 0) {
        if (solen_qjs_now_ms() > solen_qjs_turn_deadline_ms) {
            return 1;
        }
    }
    return 0;
}

static int solen_qjs_canonicalize_path(const char *in_path, char *out_buf, size_t out_size) {
#if defined(_WIN32)
    wchar_t w_in[4096];
    wchar_t w_out[4096];
    if (!in_path || MultiByteToWideChar(CP_UTF8, 0, in_path, -1, w_in, 4096) <= 0)
        return -1;
    HANDLE h = CreateFileW(
        w_in,
        0,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        NULL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS,
        NULL);
    if (h == INVALID_HANDLE_VALUE)
        return -1;
    DWORD n = GetFinalPathNameByHandleW(h, w_out, 4096, VOLUME_NAME_DOS);
    CloseHandle(h);
    if (n == 0 || n >= 4096)
        return -1;
    int utf8_len = WideCharToMultiByte(CP_UTF8, 0, w_out, -1, out_buf, (int)out_size, NULL, NULL);
    if (utf8_len <= 0)
        return -1;
    size_t slen = strlen(out_buf);
    while (slen > 1 && (out_buf[slen - 1] == '\\\\' || out_buf[slen - 1] == '/') && out_buf[slen - 2] != ':') {
        out_buf[--slen] = '\\0';
    }
    return 0;
#else
    char resolved[PATH_MAX];
    if (!realpath(in_path, resolved))
        return -1;
    size_t len = strlen(resolved);
    if (len + 1 > out_size)
        return -1;
    memcpy(out_buf, resolved, len + 1);
    return 0;
#endif
}

static int solen_qjs_is_forbidden_specifier(const char *spec) {
    if (!spec)
        return 1;
    if (!strncmp(spec, "qjs:", 4) || !strncmp(spec, "node:", 5))
        return 1;
    if (!strcmp(spec, "os") || !strcmp(spec, "std") || !strcmp(spec, "bjson"))
        return 1;
    return 0;
}

static int solen_qjs_has_allowed_js_ext(const char *path) {
    size_t len = strlen(path);
#if defined(_WIN32)
    if (len >= 3 && !_stricmp(path + len - 3, ".js"))
        return 1;
    if (len >= 4 && !_stricmp(path + len - 4, ".mjs"))
        return 1;
#else
    if (len >= 3 && !strcmp(path + len - 3, ".js"))
        return 1;
    if (len >= 4 && !strcmp(path + len - 4, ".mjs"))
        return 1;
#endif
    return 0;
}
"""


def _replace_exact(path: Path, target: str, replacement: str) -> None:
    content = path.read_text(encoding="utf-8")
    if target not in content:
        message = f"QuickJS-NG 源码安全加固锚点未命中：{path.name}"
        raise RuntimeError(message)
    path.write_text(content.replace(target, replacement, 1), encoding="utf-8")


def apply_solen_quickjs_hardening(extracted: Path) -> None:
    """对锁定版本 QuickJS-NG 源码实施沙盒加固：封死动态库与内置模块、限制目录越界、启用中断并统一 Windows UTF-8。"""
    libc_path = extracted / "quickjs-libc.c"
    qjs_path = extracted / "qjs.c"
    cmake_path = extracted / "CMakeLists.txt"

    _replace_exact(
        libc_path,
        '    f = fopen(filename, "rb");',
        "#if defined(_WIN32)\n"
        "    {\n"
        "        int wlen = filename ? MultiByteToWideChar(CP_UTF8, 0, filename, -1, NULL, 0) : 0;\n"
        "        if (wlen <= 0)\n"
        "            return NULL;\n"
        "        wchar_t *wpath = (wchar_t *)malloc((size_t)wlen * sizeof(wchar_t));\n"
        "        if (!wpath)\n"
        "            return NULL;\n"
        "        if (MultiByteToWideChar(CP_UTF8, 0, filename, -1, wpath, wlen) <= 0) {\n"
        "            free(wpath);\n"
        "            return NULL;\n"
        "        }\n"
        '        f = _wfopen(wpath, L"rb");\n'
        "        free(wpath);\n"
        "    }\n"
        "#else\n"
        '    f = fopen(filename, "rb");\n'
        "#endif",
    )

    _replace_exact(
        libc_path,
        "JSModuleDef *js_module_loader(JSContext *ctx, const char *module_name,\n"
        "                              void *opaque, JSValueConst attributes)\n"
        "{\n"
        "    if (js__has_suffix(module_name, QJS_NATIVE_MODULE_SUFFIX))\n"
        "        return js_module_loader_so(ctx, module_name);\n"
        "    return js_module_load(ctx, module_name, opaque, attributes, js_load_file);\n"
        "}",
        "extern int solen_qjs_locked;\n"
        "extern char solen_qjs_plugin_root[4096];\n"
        "extern void solen_qjs_refresh_turn_deadline(void);\n"
        "JSModuleDef *js_module_loader(JSContext *ctx, const char *module_name,\n"
        "                              void *opaque, JSValueConst attributes)\n"
        "{\n"
        "    (void)js_module_loader_so;\n"
        "    if (js__has_suffix(module_name, QJS_NATIVE_MODULE_SUFFIX) ||\n"
        '        js__has_suffix(module_name, ".so") ||\n'
        '        js__has_suffix(module_name, ".dylib") ||\n'
        '        js__has_suffix(module_name, ".dll")) {\n'
        '        JS_ThrowReferenceError(ctx, "native shared library modules are disabled in Solen runtime");\n'
        "        return NULL;\n"
        "    }\n"
        "    return js_module_load(ctx, module_name, opaque, attributes, js_load_file);\n"
        "}",
    )

    _replace_exact(
        libc_path,
        "        /* execute the pending jobs */\n        for(;;) {",
        "        solen_qjs_refresh_turn_deadline();\n        /* execute the pending jobs */\n        for(;;) {",
    )

    _replace_exact(
        qjs_path,
        '#define PROG_NAME "qjs"',
        SOLEN_QJS_SECURITY_HEADER
        + """
static char *solen_qjs_module_normalize(JSContext *ctx, const char *base_name,
                                        const char *name, void *opaque)
{
    (void)opaque;
    if (solen_qjs_locked && solen_qjs_is_forbidden_specifier(name)) {
        JS_ThrowReferenceError(ctx, "privileged built-in module '%s' is disabled in Solen sandbox", name);
        return NULL;
    }
    if (js__has_suffix(name, ".so") || js__has_suffix(name, ".dylib") || js__has_suffix(name, ".dll")) {
        JS_ThrowReferenceError(ctx, "native shared library modules are disabled in Solen runtime");
        return NULL;
    }
    /* Compute relative normalization matching QuickJS default rules */
    char *filename;
    const char *r;
    int len;
    if (name[0] != '.') {
        if (solen_qjs_locked) {
            JS_ThrowReferenceError(ctx, "bare or built-in module '%s' is disabled in Solen sandbox", name);
            return NULL;
        }
        return js_strdup(ctx, name);
    }
    r = strrchr(base_name, '/');
#if defined(_WIN32)
    {
        const char *r2 = strrchr(base_name, '\\\\');
        if (!r || (r2 && r2 > r))
            r = r2;
    }
#endif
    if (r)
        len = (int)(r - base_name);
    else
        len = 0;
    filename = js_malloc(ctx, len + strlen(name) + 2);
    if (!filename)
        return NULL;
    if (len == 0) {
        filename[0] = '\\0';
    } else {
        memcpy(filename, base_name, len);
        filename[len] = '\\0';
    }
    r = name;
    for (;;) {
        if (r[0] == '.' && (r[1] == '/' || r[1] == '\\\\')) {
            r += 2;
        } else if (r[0] == '.' && r[1] == '.' && (r[2] == '/' || r[2] == '\\\\')) {
            if (filename[0] == '\\0')
                break;
            char *p = strrchr(filename, '/');
#if defined(_WIN32)
            char *p2 = strrchr(filename, '\\\\');
            if (!p || (p2 && p2 > p))
                p = p2;
#endif
            if (!p)
                p = filename;
            if (!strcmp(p, "/.") || !strcmp(p, "/..") || !strcmp(p, ".") || !strcmp(p, ".."))
                break;
            *p = '\\0';
            r += 3;
        } else {
            break;
        }
    }
    if (filename[0] != '\\0')
        strcat(filename, "/");
    strcat(filename, r);

    if (solen_qjs_locked && solen_qjs_plugin_root[0] != '\\0') {
        char real_mod[4096];
        if (solen_qjs_canonicalize_path(filename, real_mod, sizeof(real_mod)) != 0) {
            JS_ThrowReferenceError(ctx, "could not resolve module '%s' inside plugin package", name);
            js_free(ctx, filename);
            return NULL;
        }
        size_t root_len = strlen(solen_qjs_plugin_root);
#if defined(_WIN32)
        int prefix_eq = !_strnicmp(real_mod, solen_qjs_plugin_root, root_len);
#else
        int prefix_eq = !strncmp(real_mod, solen_qjs_plugin_root, root_len);
#endif
        int inside = prefix_eq && (real_mod[root_len] == '/' || real_mod[root_len] == '\\\\');
        if (!inside || !solen_qjs_has_allowed_js_ext(real_mod)) {
            JS_ThrowReferenceError(ctx, "module '%s' escapes plugin sandbox or is not a JS module", name);
            js_free(ctx, filename);
            return NULL;
        }
    }
    return filename;
}

#define PROG_NAME "qjs"
""",
    )

    _replace_exact(
        qjs_path,
        "    /* save for later */\n    qjs__argc = argc;\n    qjs__argv = argv;",
        "#if defined(_WIN32)\n"
        "    solen_qjs_init_utf8_argv(&argc, &argv);\n"
        "#endif\n"
        "    /* save for later */\n"
        "    qjs__argc = argc;\n"
        "    qjs__argv = argv;",
    )

    _replace_exact(
        qjs_path,
        '            if (!strcmp(longopt, "stack-size")) {',
        '            if (!strcmp(longopt, "plugin-root")) {\n'
        "                if (!optarg) {\n"
        "                    if (optind >= argc) {\n"
        '                        fprintf(stderr, "expecting plugin-root directory");\n'
        "                        exit(1);\n"
        "                    }\n"
        "                    optarg = argv[optind++];\n"
        "                }\n"
        "                if (solen_qjs_canonicalize_path(\n"
        "                        optarg, solen_qjs_plugin_root, sizeof(solen_qjs_plugin_root)) != 0) {\n"
        '                    fprintf(stderr, "invalid --plugin-root directory: %s\\n", optarg);\n'
        "                    exit(1);\n"
        "                }\n"
        "                break;\n"
        "            }\n"
        '            if (!strcmp(longopt, "stack-size")) {',
    )

    _replace_exact(
        qjs_path,
        "    js_std_set_worker_new_context_func(JS_NewCustomContext);",
        "    js_std_set_worker_new_context_func(NULL);\n"
        "    JS_SetInterruptHandler(rt, solen_qjs_interrupt_handler, NULL);",
    )

    _replace_exact(
        qjs_path,
        "    JS_SetModuleLoaderFunc2(rt, NULL, js_module_loader, js_module_check_attributes, NULL);",
        "    JS_SetModuleLoaderFunc2(\n"
        "        rt, solen_qjs_module_normalize, js_module_loader, js_module_check_attributes, NULL);",
    )

    _replace_exact(
        qjs_path,
        "        for(i = 0; i < include_count; i++) {\n"
        "            if (eval_file(ctx, include_list[i], 0))\n"
        "                goto fail;\n"
        "        }",
        "        for(i = 0; i < include_count; i++) {\n"
        "            if (eval_file(ctx, include_list[i], 0))\n"
        "                goto fail;\n"
        "        }\n"
        "        if (include_count > 0 || solen_qjs_plugin_root[0] != '\\0') {\n"
        "            solen_qjs_locked = 1;\n"
        "            solen_qjs_refresh_turn_deadline();\n"
        "        }",
    )

    (extracted / "solen-utf8.manifest").write_text(SOLEN_QJS_UTF8_MANIFEST, encoding="utf-8")
    _replace_exact(
        cmake_path,
        "if (NOT WIN32)\n    set_target_properties(qjs_exe PROPERTIES ENABLE_EXPORTS TRUE)\nendif()",
        "if (NOT WIN32)\n"
        "    set_target_properties(qjs_exe PROPERTIES ENABLE_EXPORTS TRUE)\n"
        "else()\n"
        "    target_sources(qjs_exe PRIVATE solen-utf8.manifest)\n"
        "    target_link_libraries(qjs_exe PRIVATE shell32)\n"
        "endif()",
    )


def build_quickjs_from_source(source_tarball: bytes, target: Target) -> bytes:
    """从官方锁定版本的 QuickJS-NG 源码包实施安全加固并使用 CMake 原生编译出受控 `qjs` 可执行文件。"""
    src_root = BUILD / f"quickjs-{QUICKJS_VERSION}-src"
    build_dir = BUILD / f"quickjs-{QUICKJS_VERSION}-cmake"
    shutil.rmtree(src_root, ignore_errors=True)
    shutil.rmtree(build_dir, ignore_errors=True)
    src_root.mkdir(parents=True)
    with tarfile.open(fileobj=io.BytesIO(source_tarball), mode="r:gz") as tar:
        tar.extractall(src_root, filter="data")
    extracted = src_root / f"quickjs-{QUICKJS_VERSION}"
    if not (extracted / "CMakeLists.txt").is_file():
        message = f"QuickJS-NG 源码包目录结构异常：{extracted}"
        raise RuntimeError(message)
    apply_solen_quickjs_hardening(extracted)
    cmake_args = [
        "cmake",
        "-S",
        str(extracted),
        "-B",
        str(build_dir),
        *(["-G", "Ninja"] if shutil.which("ninja") is not None else []),
        "-DCMAKE_BUILD_TYPE=Release",
        # 静态链接 MSVC CRT（/MT），确保解包到独立插件运行时目录的 qjs.exe 在纯净 Windows 上零运行库依赖
        "-DCMAKE_POLICY_DEFAULT_CMP0091=NEW",
        "-DCMAKE_MSVC_RUNTIME_LIBRARY=MultiThreaded",
        "-DQJS_BUILD_EXAMPLES=OFF",
        "-DQJS_ENABLE_INSTALL=OFF",
    ]
    subprocess.run(cmake_args, check=True)
    subprocess.run(["cmake", "--build", str(build_dir), "--target", "qjs_exe"], check=True)
    built = build_dir / target.quickjs_file
    if not built.is_file():
        message = f"QuickJS-NG 编译完成但未生成 {built}"
        raise RuntimeError(message)
    return built.read_bytes()


def main() -> None:
    """为本机这个目标备好 dist；`--present` 时只看是否已备好（见 `present`），没有时退出码为 1。"""
    triple = host()
    if sys.argv[1:] == ["--present"]:
        if not present(triple):
            sys.stderr.write(f"{DIST} is not prepared by this {Path(__file__).name} for {triple}: run make runtime\n")
            raise SystemExit(1)
        return
    target = TARGETS.get(triple)
    if target is None:
        message = f"{triple} 不是应用发布的平台，没有随应用带的运行时"
        raise SystemExit(message)
    python_name = f"cpython-{PYTHON_VERSION}+{PYTHON_RELEASE}-{triple}-install_only_stripped.tar.gz"
    python_url = (
        f"https://github.com/astral-sh/python-build-standalone/releases/download/{PYTHON_RELEASE}/{python_name}"
    )
    python_package = fetch(python_url, target.python_sha256, BUILD / python_name)
    if target.quickjs_asset is not None:
        quickjs_url = (
            f"https://github.com/quickjs-ng/quickjs/releases/download/v{QUICKJS_VERSION}/{target.quickjs_asset}"
        )
        quickjs = fetch(quickjs_url, target.quickjs_sha256, BUILD / target.quickjs_asset)
    else:
        source_name = f"quickjs-v{QUICKJS_VERSION}.tar.gz"
        source_url = f"https://github.com/quickjs-ng/quickjs/archive/refs/tags/v{QUICKJS_VERSION}.tar.gz"
        source_tarball = fetch(source_url, target.quickjs_sha256, BUILD / source_name)
        quickjs = build_quickjs_from_source(source_tarball, target)

    unpacked = BUILD / "python"
    shutil.rmtree(unpacked, ignore_errors=True)
    unpacked.mkdir(parents=True)
    with tarfile.open(fileobj=io.BytesIO(python_package), mode="r:gz") as tar:
        tar.extractall(unpacked, filter="data")
    trim(unpacked, target)
    # -B：不写 .pyc，包里不带构建机的路径，产物与在哪个目录构建无关
    smoke([str(unpacked / target.python_executable), "-I", "-B", "-c", SMOKE], "ok")

    if DIST.is_symlink():
        DIST.unlink()
    shutil.rmtree(DIST, ignore_errors=True)
    DIST.mkdir(parents=True, exist_ok=True)
    quickjs_path = DIST / target.quickjs_file
    quickjs_path.write_bytes(quickjs)
    quickjs_path.chmod(0o755)
    smoke([str(quickjs_path), "-e", "print(6 * 7)"], "42")
    python = zstandard.ZstdCompressor(level=ZSTD_LEVEL).compress(pack(unpacked))
    (DIST / "python.tar.zst").write_bytes(python)
    lines = [
        f"TARGET={triple}",
        f"PYTHON_ID={PYTHON_VERSION}-{PYTHON_RELEASE}-{sha256(python)[:12]}",
        f"PYTHON_EXECUTABLE={target.python_executable}",
        f"PYTHON_ABI=cp{PYTHON_MINOR.replace('.', '')}-{triple}",
        f"QUICKJS_ID={QUICKJS_VERSION}-{sha256(quickjs)[:12]}",
        f"QUICKJS_FILE={target.quickjs_file}",
    ]
    (DIST / "bundle.env").write_text("\n".join(lines) + "\n", encoding="utf-8")
    shutil.copyfile(Path(__file__), MARKER)
    # 只写 ASCII：Windows 上标准输出是管道时按 ANSI 代码页编码，-I 下 PYTHONUTF8 不起作用
    sys.stdout.write(f"{triple}: Python {len(python) / 1e6:.1f} MB, QuickJS-NG {len(quickjs) / 1e6:.1f} MB\n")


if __name__ == "__main__":
    main()
