from __future__ import annotations

import atexit
import ctypes
import functools
import json
import os
import runpy
import ssl
import sys
import threading
import time
from pathlib import Path

BACKEND_DIR = Path(__file__).resolve().parent
APP_DIR = BACKEND_DIR / "app"
_WINDOWS_DLL_DIRECTORY_HANDLES: list[object] = []
# Keep this in sync with BACKEND_STARTUP_HEARTBEAT_PATH_ENV in src-tauri/src/app_constants.rs.
STARTUP_HEARTBEAT_ENV = "ASTRBOT_BACKEND_STARTUP_HEARTBEAT_PATH"
RUNTIME_CORE_LOCK_ENV = "ASTRBOT_DESKTOP_CORE_LOCK_PATH"
STARTUP_HEARTBEAT_INTERVAL_SECONDS = 2.0
STARTUP_HEARTBEAT_STOP_JOIN_TIMEOUT_SECONDS = 1.0


def configure_stdio_utf8() -> None:
    os.environ.setdefault("PYTHONUTF8", "1")
    os.environ.setdefault("PYTHONIOENCODING", "utf-8")

    for stream_name in ("stdout", "stderr"):
        stream = getattr(sys, stream_name, None)
        reconfigure = getattr(stream, "reconfigure", None)
        if not callable(reconfigure):
            continue
        try:
            reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            continue


def configure_windows_dll_search_path() -> None:
    if sys.platform != "win32" or not hasattr(os, "add_dll_directory"):
        return

    runtime_executable_dir = Path(sys.executable).resolve().parent
    site_packages_dirs = [
        runtime_executable_dir / "Lib" / "site-packages",
        BACKEND_DIR / "python" / "Lib" / "site-packages",
    ]
    candidates = [
        runtime_executable_dir,
        runtime_executable_dir / "DLLs",
        BACKEND_DIR / "python",
        BACKEND_DIR / "python" / "DLLs",
    ]
    for site_packages_dir in site_packages_dirs:
        candidates.extend(
            [
                site_packages_dir / "cryptography.libs",
                site_packages_dir / "cryptography" / "hazmat" / "bindings",
            ],
        )

    normalized_added: set[str] = set()
    path_entries: list[str] = []
    for candidate in candidates:
        if not candidate.is_dir():
            continue
        candidate_str = str(candidate)
        candidate_key = candidate_str.lower()
        if candidate_key in normalized_added:
            continue
        normalized_added.add(candidate_key)
        path_entries.append(candidate_str)
        try:
            _WINDOWS_DLL_DIRECTORY_HANDLES.append(
                os.add_dll_directory(candidate_str),
            )
        except OSError:
            continue

    if path_entries:
        existing_path = os.environ.get("PATH", "")
        os.environ["PATH"] = (
            ";".join(path_entries + [existing_path])
            if existing_path
            else ";".join(path_entries)
        )


def preload_windows_runtime_dlls() -> None:
    if sys.platform != "win32":
        return

    runtime_executable_dir = Path(sys.executable).resolve().parent
    runtime_dll_dir = runtime_executable_dir / "DLLs"
    backend_runtime_dir = BACKEND_DIR / "python"
    backend_runtime_dll_dir = backend_runtime_dir / "DLLs"
    candidate_dirs = [
        runtime_executable_dir,
        runtime_dll_dir,
        backend_runtime_dir,
        backend_runtime_dll_dir,
    ]
    patterns = [
        "python3.dll",
        "python*.dll",
        "vcruntime*.dll",
        "libcrypto-*.dll",
        "libssl-*.dll",
    ]
    loaded: set[str] = set()
    for candidate_dir in candidate_dirs:
        if not candidate_dir.is_dir():
            continue
        for pattern in patterns:
            for dll_path in candidate_dir.glob(pattern):
                normalized_path = str(dll_path.resolve()).lower()
                if normalized_path in loaded:
                    continue
                loaded.add(normalized_path)
                try:
                    ctypes.WinDLL(str(dll_path))
                except OSError:
                    continue


_UNSET = object()
_ORIGINAL_SSL_CONTEXT = None
_ORIGINAL_CREATE_DEFAULT_CONTEXT = None
_ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = None
_TRUSTSTORE_INJECTED = False


def _get_explicit_ssl_cert_env() -> tuple[str | None, str | None]:
    # OpenSSL reads SSL_CERT_FILE and SSL_CERT_DIR from the process environment
    # independently of Python's -E / -I (ignore_environment) flags.
    # Preserve exact non-empty values (including leading/trailing whitespace).
    cafile = os.environ.get("SSL_CERT_FILE") or None
    capath = os.environ.get("SSL_CERT_DIR") or None
    return cafile, capath


def _has_explicit_ssl_cert_env() -> bool:
    cafile, capath = _get_explicit_ssl_cert_env()
    return cafile is not None or capath is not None


def _patch_truststore_load_default_certs(truststore_module: object) -> None:
    """Prevent truststore.SSLContext.load_default_certs(SERVER_AUTH) from entering
    CPython's Windows OpenSSL system-store loader (Applink crash #130).

    On Windows, truststore verifies SERVER_AUTH chains via CryptoAPI directly and
    does not use OpenSSL's X509_STORE populated by load_default_certs().
    """
    global _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS
    ctx_cls = getattr(truststore_module, "SSLContext", None)
    orig_load = getattr(ctx_cls, "load_default_certs", None)
    if ctx_cls is None or not callable(orig_load):
        return
    if getattr(orig_load, "_astrbot_windows_safe_load_default_certs", None) is True:
        return

    _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = orig_load

    @functools.wraps(orig_load)
    def safe_load_default_certs(
        self: object, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
    ) -> None:
        if purpose == ssl.Purpose.SERVER_AUTH:
            return None
        return orig_load(self, purpose)

    setattr(safe_load_default_certs, "_astrbot_windows_safe_load_default_certs", True)
    setattr(ctx_cls, "load_default_certs", safe_load_default_certs)


def _make_client_only_ssl_context_class(
    orig_ssl_context: object,
    truststore_ssl_context: object,
) -> type:
    """Create an ssl.SSLContext dispatcher that routes only PROTOCOL_TLS_CLIENT
    to truststore while keeping the original stdlib SSLContext for server-side
    and protocol-agnostic TLS contexts.

    Inheriting directly from orig_ssl_context.__bases__ (_ssl._SSLContext) rather
    than orig_ssl_context avoids RecursionError in stdlib ssl.SSLContext property
    setters that evaluate super(SSLContext, SSLContext) through module globals.
    """
    if not callable(orig_ssl_context):
        raise TypeError("ssl.SSLContext is not callable")
    if not callable(truststore_ssl_context):
        raise TypeError("truststore.SSLContext is not callable")

    orig_is_type = isinstance(orig_ssl_context, type)
    bases = (
        orig_ssl_context.__bases__
        if orig_is_type and orig_ssl_context.__bases__
        else (object,)
    )
    base_meta = type(orig_ssl_context) if orig_is_type else type
    type_targets = tuple(
        cls
        for cls in (orig_ssl_context, truststore_ssl_context)
        if isinstance(cls, type)
    )
    dispatcher_cls: type | None = None

    class _ClientTruststoreSSLContextMeta(base_meta):
        def __new__(
            mcs: type,
            name: str,
            cls_bases: tuple[type, ...],
            namespace: dict[str, object],
            **kwargs: object,
        ) -> type:
            if (
                dispatcher_cls is not None
                and dispatcher_cls in cls_bases
                and orig_is_type
            ):
                remapped_bases = tuple(
                    orig_ssl_context if base is dispatcher_cls else base
                    for base in cls_bases
                )
                return base_meta(name, remapped_bases, namespace, **kwargs)
            return super().__new__(mcs, name, cls_bases, namespace, **kwargs)

        def __call__(
            cls,
            protocol: object = _UNSET,
            *args: object,
            **kwargs: object,
        ) -> object:
            if cls is dispatcher_cls:
                if protocol == ssl.PROTOCOL_TLS_CLIENT and not args and not kwargs:
                    return truststore_ssl_context(protocol)
                if protocol is _UNSET:
                    return orig_ssl_context(*args, **kwargs)
                return orig_ssl_context(protocol, *args, **kwargs)
            if protocol is _UNSET:
                return super().__call__(*args, **kwargs)
            return super().__call__(protocol, *args, **kwargs)

        def __instancecheck__(cls, instance: object) -> bool:
            if cls is dispatcher_cls:
                return super().__instancecheck__(instance) or (
                    bool(type_targets) and isinstance(instance, type_targets)
                )
            return super().__instancecheck__(instance)

        def __subclasscheck__(cls, subclass: type) -> bool:
            if cls is dispatcher_cls:
                return super().__subclasscheck__(subclass) or (
                    bool(type_targets) and issubclass(subclass, type_targets)
                )
            return super().__subclasscheck__(subclass)

        def __getattr__(cls, name: str) -> object:
            return getattr(orig_ssl_context, name)

    dispatcher_cls = _ClientTruststoreSSLContextMeta(
        getattr(orig_ssl_context, "__name__", "SSLContext"),
        bases,
        {
            "__module__": getattr(orig_ssl_context, "__module__", ssl.__name__),
            "__qualname__": getattr(orig_ssl_context, "__qualname__", "SSLContext"),
        },
    )
    return dispatcher_cls


def _install_client_only_ssl_context(
    orig_ssl_context: object,
    truststore_module: object,
) -> None:
    truststore_ssl_context = getattr(truststore_module, "SSLContext", None)
    if not callable(truststore_ssl_context):
        raise AttributeError("truststore.SSLContext is not callable")
    ssl.SSLContext = _make_client_only_ssl_context_class(  # type: ignore[misc]
        orig_ssl_context,
        truststore_ssl_context,
    )


def _snapshot_ssl_injection_state(truststore_module: object) -> dict[str, object]:
    urllib3_ssl = sys.modules.get("urllib3.util.ssl_")
    requests_adapters = sys.modules.get("requests.adapters")
    truststore_ctx_cls = getattr(truststore_module, "SSLContext", None)
    return {
        "ssl_context": ssl.SSLContext,
        "urllib3_ssl_context": (
            getattr(urllib3_ssl, "SSLContext", _UNSET)
            if urllib3_ssl is not None
            else _UNSET
        ),
        "requests_preloaded_ssl_context": (
            getattr(requests_adapters, "_preloaded_ssl_context", _UNSET)
            if requests_adapters is not None
            else _UNSET
        ),
        "truststore_load_default_certs": (
            getattr(truststore_ctx_cls, "load_default_certs", _UNSET)
            if truststore_ctx_cls is not None
            else _UNSET
        ),
        "orig_truststore_load_default_certs": _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS,
    }


def _rollback_ssl_injection_state(
    snapshot: dict[str, object],
    truststore_module: object,
) -> None:
    global _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS

    extract_from_ssl = getattr(truststore_module, "extract_from_ssl", None)
    if callable(extract_from_ssl):
        try:
            extract_from_ssl()
        except Exception:
            pass

    pre_ssl_context = snapshot["ssl_context"]
    ssl.SSLContext = pre_ssl_context  # type: ignore[misc]

    urllib3_ssl = sys.modules.get("urllib3.util.ssl_")
    if urllib3_ssl is not None:
        if snapshot["urllib3_ssl_context"] is not _UNSET:
            setattr(urllib3_ssl, "SSLContext", snapshot["urllib3_ssl_context"])
        elif hasattr(urllib3_ssl, "SSLContext"):
            setattr(urllib3_ssl, "SSLContext", pre_ssl_context)

    truststore_ctx_cls = getattr(truststore_module, "SSLContext", None)
    requests_adapters = sys.modules.get("requests.adapters")
    if requests_adapters is not None:
        if snapshot["requests_preloaded_ssl_context"] is not _UNSET:
            setattr(
                requests_adapters,
                "_preloaded_ssl_context",
                snapshot["requests_preloaded_ssl_context"],
            )
        elif hasattr(requests_adapters, "_preloaded_ssl_context"):
            current_preloaded = getattr(
                requests_adapters, "_preloaded_ssl_context", None
            )
            if (
                current_preloaded is not None
                and isinstance(truststore_ctx_cls, type)
                and isinstance(current_preloaded, truststore_ctx_cls)
            ):
                setattr(requests_adapters, "_preloaded_ssl_context", None)

    saved_load_default_certs = snapshot["truststore_load_default_certs"]
    if (
        truststore_ctx_cls is not None
        and saved_load_default_certs is not _UNSET
        and getattr(truststore_ctx_cls, "load_default_certs", _UNSET)
        is not saved_load_default_certs
    ):
        try:
            setattr(truststore_ctx_cls, "load_default_certs", saved_load_default_certs)
        except Exception:
            pass
    _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = snapshot[
        "orig_truststore_load_default_certs"
    ]


def _create_truststore_default_server_auth_context() -> ssl.SSLContext:
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    context.verify_mode = ssl.CERT_REQUIRED
    context.check_hostname = True
    if hasattr(context, "keylog_filename"):
        keylogfile = os.environ.get("SSLKEYLOGFILE")
        if keylogfile and not sys.flags.ignore_environment:
            context.keylog_filename = keylogfile
    return context


# Configure Windows TLS verification without triggering OpenSSL Applink crashes:
# 1. When SSL_CERT_FILE or SSL_CERT_DIR is configured, skip truststore so custom
#    CA roots are honored, and forward those paths explicitly to
#    ssl.create_default_context to avoid OpenSSL's implicit Windows store load.
# 2. Otherwise prefer truststore for outbound client TLS contexts (while keeping
#    the original stdlib ssl.SSLContext for server-side TLS such as the HTTPS
#    dashboard), with both a safe create_default_context wrapper and a
#    SERVER_AUTH load_default_certs guard so callers (including aiohttp at
#    import time) never re-enter CPython's OpenSSL Windows system-store loader.
# 3. Roll back all pre-injection SSL hooks atomically and fall back to patching
#    ssl.create_default_context with certifi when truststore is unavailable or
#    fails and neither caller CA args nor SSL_CERT_FILE / SSL_CERT_DIR are set.
def configure_windows_safe_default_ssl_context() -> None:
    global _ORIGINAL_SSL_CONTEXT, _ORIGINAL_CREATE_DEFAULT_CONTEXT, _TRUSTSTORE_INJECTED
    if sys.platform != "win32":
        return
    if _ORIGINAL_CREATE_DEFAULT_CONTEXT is not None:
        return

    has_explicit_ssl_cert_env = _has_explicit_ssl_cert_env()
    if not has_explicit_ssl_cert_env and not _TRUSTSTORE_INJECTED:
        try:
            import truststore
        except ImportError:
            truststore = None

        if truststore is not None:
            snapshot = _snapshot_ssl_injection_state(truststore)
            try:
                truststore.inject_into_ssl()
                _patch_truststore_load_default_certs(truststore)
                _install_client_only_ssl_context(snapshot["ssl_context"], truststore)
            except Exception as exc:
                _rollback_ssl_injection_state(snapshot, truststore)
                print(
                    f"[ssl-context] truststore injection failed ({exc.__class__.__name__}: {exc}); falling back to certifi",
                    file=sys.stderr,
                )
            else:
                _ORIGINAL_SSL_CONTEXT = snapshot["ssl_context"]
                _TRUSTSTORE_INJECTED = True

    try:
        import certifi
    except ImportError:
        certifi = None

    if not _TRUSTSTORE_INJECTED and certifi is None and not has_explicit_ssl_cert_env:
        print(
            "[ssl-context] certifi not available; skipping safe default context patch",
            file=sys.stderr,
        )
        return

    _ORIGINAL_CREATE_DEFAULT_CONTEXT = ssl.create_default_context

    # The launcher owns this process, so patching ssl globally is intentional.
    @functools.wraps(_ORIGINAL_CREATE_DEFAULT_CONTEXT)
    def create_default_context(
        purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH,
        *,
        cafile: str | None = None,
        capath: str | None = None,
        cadata: str | bytes | None = None,
    ) -> ssl.SSLContext:
        if (
            purpose == ssl.Purpose.SERVER_AUTH
            and cafile is None
            and capath is None
            and cadata is None
        ):
            env_cafile, env_capath = _get_explicit_ssl_cert_env()
            if env_cafile is not None or env_capath is not None:
                cafile = env_cafile
                capath = env_capath
            elif _TRUSTSTORE_INJECTED:
                return _create_truststore_default_server_auth_context()
            elif certifi is not None:
                cafile = certifi.where()
        return _ORIGINAL_CREATE_DEFAULT_CONTEXT(
            purpose,
            cafile=cafile,
            capath=capath,
            cadata=cadata,
        )

    ssl.create_default_context = create_default_context


def resolve_startup_heartbeat_path() -> Path | None:
    raw = os.environ.get(STARTUP_HEARTBEAT_ENV, "").strip()
    if not raw:
        return None
    return Path(raw)


def build_heartbeat_payload(state: str) -> dict[str, object]:
    return {
        "pid": os.getpid(),
        "state": state,
        "updated_at_ms": int(time.time() * 1000),
    }


def atomic_write_json(path: Path, payload: dict[str, object]) -> None:
    temp_path = path.with_name(f"{path.name}.tmp")
    temp_path.write_text(
        json.dumps(payload, separators=(",", ":")),
        encoding="utf-8",
    )
    try:
        temp_path.replace(path)
    except Exception:
        try:
            temp_path.unlink(missing_ok=True)
        except Exception:
            pass
        raise


def write_startup_heartbeat(
    path: Path, state: str, *, warn_on_error: bool = False
) -> bool:
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        atomic_write_json(path, build_heartbeat_payload(state))
        return True
    except Exception as exc:
        if warn_on_error:
            print(
                f"[startup-heartbeat] failed to write heartbeat to {path}: {exc.__class__.__name__}: {exc}",
                file=sys.stderr,
            )
        return False


def heartbeat_loop(
    path: Path, interval_seconds: float, stop_event: threading.Event
) -> None:
    # At least one successful write has happened.
    had_successful_write = False
    # A warning has already been emitted since the last successful write.
    warning_emitted_since_last_success = False

    def should_warn() -> bool:
        # Before the first successful heartbeat we want every failure to surface so startup
        # path/permission issues stay visible. After a success, only warn on the first failure in
        # each consecutive failure run to avoid log spam.
        return (not had_successful_write) or (not warning_emitted_since_last_success)

    ok = write_startup_heartbeat(path, "starting", warn_on_error=True)
    if ok:
        had_successful_write = True
    else:
        warning_emitted_since_last_success = True

    while not stop_event.wait(interval_seconds):
        warn_now = should_warn()
        ok = write_startup_heartbeat(path, "starting", warn_on_error=warn_now)
        if ok:
            had_successful_write = True
            warning_emitted_since_last_success = False
        elif warn_now:
            warning_emitted_since_last_success = True


def start_startup_heartbeat() -> None:
    heartbeat_path = resolve_startup_heartbeat_path()
    if heartbeat_path is None:
        return

    stop_event = threading.Event()
    thread = threading.Thread(
        target=heartbeat_loop,
        args=(heartbeat_path, STARTUP_HEARTBEAT_INTERVAL_SECONDS, stop_event),
        name="astrbot-startup-heartbeat",
        daemon=True,
    )

    def on_exit() -> None:
        stop_event.set()
        thread.join(timeout=STARTUP_HEARTBEAT_STOP_JOIN_TIMEOUT_SECONDS)
        write_startup_heartbeat(heartbeat_path, "stopping", warn_on_error=True)

    thread.start()
    atexit.register(on_exit)


def configure_runtime_core_lock_path() -> None:
    lock_path = APP_DIR / "runtime-core-lock.json"
    if lock_path.is_file():
        os.environ.setdefault(RUNTIME_CORE_LOCK_ENV, str(lock_path))


def main() -> None:
    configure_stdio_utf8()
    configure_windows_dll_search_path()
    preload_windows_runtime_dlls()
    configure_windows_safe_default_ssl_context()
    start_startup_heartbeat()
    configure_runtime_core_lock_path()

    sys.path.insert(0, str(APP_DIR))

    main_file = APP_DIR / "main.py"
    if not main_file.is_file():
        raise FileNotFoundError(f"Backend entrypoint not found: {main_file}")

    sys.argv[0] = str(main_file)
    runpy.run_path(str(main_file), run_name="__main__")


if __name__ == "__main__":
    main()
