from __future__ import annotations

import _thread
import atexit
import contextlib
import ctypes
import functools
import inspect
import json
import os
import runpy
import signal
import ssl
import sys
import threading
import time
import types
from pathlib import Path

BACKEND_DIR = Path(__file__).resolve().parent
APP_DIR = BACKEND_DIR / "app"
_WINDOWS_DLL_DIRECTORY_HANDLES: list[object] = []
# Keep this in sync with BACKEND_STARTUP_HEARTBEAT_PATH_ENV in src-tauri/src/app_constants.rs.
STARTUP_HEARTBEAT_ENV = "ASTRBOT_BACKEND_STARTUP_HEARTBEAT_PATH"
# Keep this in sync with BACKEND_SHUTDOWN_EVENT_ENV in src-tauri/src/app_constants.rs.
SHUTDOWN_EVENT_ENV = "ASTRBOT_BACKEND_SHUTDOWN_EVENT"
RUNTIME_CORE_LOCK_ENV = "ASTRBOT_DESKTOP_CORE_LOCK_PATH"
STARTUP_HEARTBEAT_INTERVAL_SECONDS = 2.0
STARTUP_HEARTBEAT_STOP_JOIN_TIMEOUT_SECONDS = 1.0
SHUTDOWN_EVENT_POLL_TIMEOUT_MS = 200
SHUTDOWN_WATCHER_STOP_JOIN_TIMEOUT_SECONDS = 1.0
_WIN32_SYNCHRONIZE = 0x00100000
_WIN32_WAIT_OBJECT_0 = 0x00000000
_WIN32_WAIT_TIMEOUT = 0x00000102
_WIN32_WAIT_FAILED = 0xFFFFFFFF
_SHUTDOWN_REQUESTED = threading.Event()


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
_ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
_ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = None
_TRUSTSTORE_INJECTED = False
_TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = False
_DEFERRED_SSL_IMPORT_HOOK: object | None = None
_WARNED_INVALID_SSL_CERT_ENVS: set[tuple[str, str]] = set()
_SSL_DISPATCH_STATE = threading.local()
_SSL_SNAPSHOT_ATTRS = (
    "SSLContext",
    "create_default_context",
    "_create_default_https_context",
    "_create_stdlib_context",
    "_create_unverified_context",
)
_TRUSTSTORE_PATCHED_ATTRS = (
    "load_default_certs",
    "load_verify_locations",
    "wrap_socket",
    "wrap_bio",
    "get_ca_certs",
    "cert_store_stats",
)


def _warn_ssl_context(message: str) -> None:
    print(f"[ssl-context] {message}", file=sys.stderr)


@contextlib.contextmanager
def _force_original_ssl_context():
    depth = getattr(_SSL_DISPATCH_STATE, "force_original_depth", 0)
    _SSL_DISPATCH_STATE.force_original_depth = depth + 1
    try:
        yield
    finally:
        _SSL_DISPATCH_STATE.force_original_depth = depth


def _resolve_existing_ssl_cert_env(
    env_name: str,
    validator: object,
    kind_label: str,
) -> str | None:
    raw_value = os.environ.get(env_name)
    if not raw_value:
        return None
    stripped = raw_value.strip()
    candidates = [raw_value]
    if stripped and stripped != raw_value:
        candidates.append(stripped)
    for candidate in candidates:
        try:
            if validator(candidate):  # type: ignore[operator]
                return candidate
        except (OSError, ValueError):
            continue
    warn_key = (env_name, raw_value)
    if warn_key not in _WARNED_INVALID_SSL_CERT_ENVS:
        _WARNED_INVALID_SSL_CERT_ENVS.add(warn_key)
        _warn_ssl_context(
            f"ignoring {env_name}={raw_value!r} because the {kind_label} does not exist; "
            "falling back to default certificate verification"
        )
    return None


def _get_explicit_ssl_cert_env() -> tuple[str | None, str | None]:
    # OpenSSL reads SSL_CERT_FILE and SSL_CERT_DIR from the process environment
    # independently of Python's -E / -I (ignore_environment) flags, and
    # ssl.get_default_verify_paths() ignores nonexistent paths instead of
    # crashing context construction or producing an empty CA store.
    cafile = _resolve_existing_ssl_cert_env("SSL_CERT_FILE", os.path.isfile, "file")
    capath = _resolve_existing_ssl_cert_env("SSL_CERT_DIR", os.path.isdir, "directory")
    return cafile, capath


def _has_explicit_ssl_cert_env() -> bool:
    cafile, capath = _get_explicit_ssl_cert_env()
    return cafile is not None or capath is not None


def _wrap_truststore_stdlib_delegated_method(
    ctx_cls: object,
    method_name: str,
    *,
    warn_if_missing: bool = True,
) -> None:
    orig_method = getattr(ctx_cls, method_name, None)
    if not callable(orig_method):
        if warn_if_missing:
            _warn_ssl_context(
                f"truststore.SSLContext.{method_name} is missing or not callable; "
                "explicit CA isolation on direct truststore contexts may be degraded"
            )
        return
    if getattr(orig_method, "_astrbot_windows_explicit_ca_guard", None) is True:
        return

    @functools.wraps(orig_method)
    def guarded_method(self: object, *args: object, **kwargs: object) -> object:
        ctx_lock = getattr(self, "_ctx_lock", None)
        with ctx_lock if ctx_lock is not None else contextlib.nullcontext():
            use_stdlib = bool(getattr(self, "_astrbot_use_stdlib_verify", False))
            inner_ctx = getattr(self, "_ctx", None) if use_stdlib else None
        if use_stdlib:
            inner_method = (
                getattr(inner_ctx, method_name, None)
                if inner_ctx is not None
                else None
            )
            if callable(inner_method):
                return inner_method(*args, **kwargs)
            _warn_ssl_context(
                f"truststore.SSLContext._ctx.{method_name} is unavailable after "
                f"load_verify_locations(); falling back to truststore {method_name}"
            )
        return orig_method(self, *args, **kwargs)

    setattr(guarded_method, "_astrbot_windows_explicit_ca_guard", True)
    setattr(guarded_method, "_astrbot_original_callable", orig_method)
    setattr(ctx_cls, method_name, guarded_method)


def _patch_truststore_ssl_context_methods(truststore_module: object) -> None:
    """Guard truststore.SSLContext on Windows:
    1. Skip SERVER_AUTH load_default_certs() so callers never enter CPython's
       Windows OpenSSL system-store loader (Applink crash #130).
    2. If a caller explicitly configures CA roots via load_verify_locations()
       on a truststore.SSLContext after construction, switch that instance's
       wrap_socket()/wrap_bio()/get_ca_certs()/cert_store_stats() back to its
       underlying stdlib OpenSSL context so Windows system roots are not
       consulted ahead of the caller's bundle.
    """
    global _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS
    global _TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED
    _TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = False

    ctx_cls = getattr(truststore_module, "SSLContext", None)
    if ctx_cls is None:
        _warn_ssl_context(
            "truststore.SSLContext is missing; skipping truststore method guards"
        )
        return

    orig_load = getattr(ctx_cls, "load_default_certs", None)
    if not callable(orig_load):
        _warn_ssl_context(
            "truststore.SSLContext.load_default_certs is missing or not callable; "
            "skipping Windows load_default_certs guard"
        )
    elif (
        getattr(orig_load, "_astrbot_windows_safe_load_default_certs", None)
        is True
    ):
        _TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = True
    else:
        _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = orig_load

        @functools.wraps(orig_load)
        def safe_load_default_certs(
            self: object, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
        ) -> None:
            if purpose == ssl.Purpose.SERVER_AUTH:
                return None
            return orig_load(self, purpose)

        setattr(
            safe_load_default_certs, "_astrbot_windows_safe_load_default_certs", True
        )
        setattr(safe_load_default_certs, "_astrbot_original_callable", orig_load)
        setattr(ctx_cls, "load_default_certs", safe_load_default_certs)
        _TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = True

    orig_load_verify = getattr(ctx_cls, "load_verify_locations", None)
    if not callable(orig_load_verify):
        _warn_ssl_context(
            "truststore.SSLContext.load_verify_locations is missing or not callable; "
            "explicit CA isolation on direct truststore contexts may be degraded"
        )
    elif (
        getattr(orig_load_verify, "_astrbot_windows_explicit_ca_guard", None)
        is not True
    ):

        @functools.wraps(orig_load_verify)
        def guarded_load_verify_locations(
            self: object,
            cafile: object = None,
            capath: object = None,
            cadata: object = None,
        ) -> object:
            result = orig_load_verify(
                self, cafile=cafile, capath=capath, cadata=cadata
            )
            if cafile is not None or capath is not None or cadata is not None:
                ctx_lock = getattr(self, "_ctx_lock", None)
                inner_ctx = getattr(self, "_ctx", None)
                missing_internals: list[str] = []
                if inner_ctx is None:
                    missing_internals.append("_ctx")
                else:
                    if not hasattr(inner_ctx, "sslsocket_class"):
                        missing_internals.append("_ctx.sslsocket_class")
                    if not hasattr(inner_ctx, "sslobject_class"):
                        missing_internals.append("_ctx.sslobject_class")
                if ctx_lock is None:
                    missing_internals.append("_ctx_lock")
                if missing_internals:
                    _warn_ssl_context(
                        "truststore.SSLContext is missing expected internals "
                        f"({', '.join(missing_internals)}); explicit CA isolation "
                        "on load_verify_locations() may be degraded"
                    )
                with ctx_lock if ctx_lock is not None else contextlib.nullcontext():
                    setattr(self, "_astrbot_use_stdlib_verify", True)
                    if inner_ctx is not None:
                        if hasattr(inner_ctx, "sslsocket_class"):
                            inner_ctx.sslsocket_class = ssl.SSLSocket
                        if hasattr(inner_ctx, "sslobject_class"):
                            inner_ctx.sslobject_class = ssl.SSLObject
            return result

        setattr(
            guarded_load_verify_locations, "_astrbot_windows_explicit_ca_guard", True
        )
        setattr(
            guarded_load_verify_locations,
            "_astrbot_original_callable",
            orig_load_verify,
        )
        setattr(ctx_cls, "load_verify_locations", guarded_load_verify_locations)

    _wrap_truststore_stdlib_delegated_method(ctx_cls, "wrap_socket", warn_if_missing=True)
    _wrap_truststore_stdlib_delegated_method(ctx_cls, "wrap_bio", warn_if_missing=True)
    _wrap_truststore_stdlib_delegated_method(ctx_cls, "get_ca_certs", warn_if_missing=False)
    _wrap_truststore_stdlib_delegated_method(ctx_cls, "cert_store_stats", warn_if_missing=False)


def _is_requests_preloaded_ssl_context(ssl_context: object) -> bool:
    if ssl_context is None:
        return False
    requests_adapters = sys.modules.get("requests.adapters")
    if requests_adapters is None:
        return False
    preloaded = getattr(requests_adapters, "_preloaded_ssl_context", None)
    return preloaded is not None and ssl_context is preloaded


def _wrap_urllib3_explicit_ca_callable(orig_fn: object) -> object:
    """Wrap a urllib3 TLS setup helper so calls supplying explicit CA settings
    (ca_certs, ca_cert_dir, or ca_cert_data) construct the original stdlib
    ssl.SSLContext instead of truststore.SSLContext (and detach Requests
    2.32-2.33's shared _preloaded_ssl_context singleton so it is never
    permanently mutated via load_verify_locations()).
    """
    if not callable(orig_fn):
        return orig_fn
    if getattr(orig_fn, "_astrbot_windows_explicit_ca_guard", None) is True:
        return orig_fn

    param_indices: dict[str, int] = {}
    try:
        params = list(inspect.signature(orig_fn).parameters.values())
        param_names = {param.name for param in params}
        has_var_keyword = any(
            param.kind == inspect.Parameter.VAR_KEYWORD for param in params
        )
        if not has_var_keyword and not (
            param_names & {"ca_certs", "ca_cert_dir", "ca_cert_data"}
        ):
            fn_name = getattr(orig_fn, "__qualname__", getattr(orig_fn, "__name__", repr(orig_fn)))
            _warn_ssl_context(
                f"urllib3 hook target {fn_name} has none of the expected CA parameters "
                "(ca_certs, ca_cert_dir, ca_cert_data); explicit CA isolation may be degraded"
            )
        for idx, param in enumerate(params):
            if param.kind in (
                inspect.Parameter.POSITIONAL_ONLY,
                inspect.Parameter.POSITIONAL_OR_KEYWORD,
            ) and param.name in (
                "ssl_context",
                "ca_certs",
                "ca_cert_dir",
                "ca_cert_data",
            ):
                param_indices[param.name] = idx
    except (TypeError, ValueError):
        pass

    ssl_ctx_idx = param_indices.get("ssl_context")
    ca_indices = tuple(
        param_indices[name]
        for name in ("ca_certs", "ca_cert_dir", "ca_cert_data")
        if name in param_indices
    )

    @functools.wraps(orig_fn)
    def guarded_urllib3_ssl_call(*args: object, **kwargs: object) -> object:
        ssl_context = kwargs.get("ssl_context")
        if (
            ssl_context is None
            and "ssl_context" not in kwargs
            and ssl_ctx_idx is not None
            and ssl_ctx_idx < len(args)
        ):
            ssl_context = args[ssl_ctx_idx]

        has_explicit_ca = bool(
            kwargs.get("ca_certs")
            or kwargs.get("ca_cert_dir")
            or kwargs.get("ca_cert_data")
            or any(idx < len(args) and bool(args[idx]) for idx in ca_indices)
        )
        if has_explicit_ca:
            if ssl_context is None:
                with _force_original_ssl_context():
                    return orig_fn(*args, **kwargs)
            if _is_requests_preloaded_ssl_context(ssl_context):
                if "ssl_context" in kwargs:
                    updated_kwargs = dict(kwargs)
                    updated_kwargs["ssl_context"] = None
                    with _force_original_ssl_context():
                        return orig_fn(*args, **updated_kwargs)
                if ssl_ctx_idx is not None and ssl_ctx_idx < len(args):
                    updated_args = list(args)
                    updated_args[ssl_ctx_idx] = None
                    with _force_original_ssl_context():
                        return orig_fn(*updated_args, **kwargs)
        return orig_fn(*args, **kwargs)

    setattr(guarded_urllib3_ssl_call, "_astrbot_windows_explicit_ca_guard", True)
    setattr(guarded_urllib3_ssl_call, "_astrbot_original_callable", orig_fn)
    return guarded_urllib3_ssl_call


def _patch_urllib3_ssl_module(urllib3_ssl: object) -> tuple[object, object]:
    current_wrap = getattr(urllib3_ssl, "ssl_wrap_socket", None)
    if not callable(current_wrap):
        _warn_ssl_context(
            "urllib3.util.ssl_.ssl_wrap_socket is missing or not callable; "
            "explicit CA isolation for urllib3 may be degraded"
        )
        return None, None
    wrapped_wrap = _wrap_urllib3_explicit_ca_callable(current_wrap)
    if wrapped_wrap is not current_wrap:
        setattr(urllib3_ssl, "ssl_wrap_socket", wrapped_wrap)
    return current_wrap, wrapped_wrap


def _patch_urllib3_connection_module(
    urllib3_conn: object,
    orig_ssl_wrap_socket: object = None,
    wrapped_ssl_wrap_socket: object = None,
) -> None:
    missing_attrs: list[str] = []
    current_match = getattr(
        urllib3_conn, "_ssl_wrap_socket_and_match_hostname", None
    )
    if callable(current_match):
        wrapped_match = _wrap_urllib3_explicit_ca_callable(current_match)
        if wrapped_match is not current_match:
            setattr(
                urllib3_conn,
                "_ssl_wrap_socket_and_match_hostname",
                wrapped_match,
            )
    else:
        missing_attrs.append("_ssl_wrap_socket_and_match_hostname")

    conn_wrap = getattr(urllib3_conn, "ssl_wrap_socket", None)
    if callable(conn_wrap):
        if (
            orig_ssl_wrap_socket is not None
            and wrapped_ssl_wrap_socket is not None
            and conn_wrap is orig_ssl_wrap_socket
        ):
            setattr(urllib3_conn, "ssl_wrap_socket", wrapped_ssl_wrap_socket)
        else:
            wrapped_conn_wrap = _wrap_urllib3_explicit_ca_callable(conn_wrap)
            if wrapped_conn_wrap is not conn_wrap:
                setattr(urllib3_conn, "ssl_wrap_socket", wrapped_conn_wrap)
    else:
        missing_attrs.append("ssl_wrap_socket")

    if missing_attrs:
        _warn_ssl_context(
            "urllib3.connection is missing expected hook attribute(s) "
            f"({', '.join(missing_attrs)}); explicit CA isolation for urllib3 may be degraded"
        )


def _patch_urllib3_explicit_ca_wrappers() -> None:
    """Keep explicitly configured urllib3/Requests connections on the original
    stdlib ssl.SSLContext verifier while preserving truststore for default
    verification.
    """
    orig_ssl_wrap_socket = None
    wrapped_ssl_wrap_socket = None
    urllib3_ssl = sys.modules.get("urllib3.util.ssl_")
    if urllib3_ssl is not None:
        orig_ssl_wrap_socket, wrapped_ssl_wrap_socket = _patch_urllib3_ssl_module(
            urllib3_ssl
        )

    urllib3_conn = sys.modules.get("urllib3.connection")
    if urllib3_conn is not None:
        _patch_urllib3_connection_module(
            urllib3_conn,
            orig_ssl_wrap_socket=orig_ssl_wrap_socket,
            wrapped_ssl_wrap_socket=wrapped_ssl_wrap_socket,
        )


def _patch_requests_default_verify_wrapper(
    requests_adapters: object | None = None,
) -> None:
    """Keep Requests default verification (verify=True) on truststore instead of
    forcing DEFAULT_CA_BUNDLE_PATH (certifi) onto urllib3 connections, while
    preserving explicit verify=<path>, verify=certifi.where(), verify=False,
    REQUESTS_CA_BUNDLE/CURL_CA_BUNDLE, and client mTLS cert handling.

    Patches requests.adapters immediately if already loaded, and pairs with
    _DeferredSSLHookFinder so requests.adapters is also hooked on demand when
    imported after truststore injection without eagerly importing requests.
    """
    if requests_adapters is None:
        requests_adapters = sys.modules.get("requests.adapters")
    if requests_adapters is None:
        return

    http_adapter = getattr(requests_adapters, "HTTPAdapter", None)
    if http_adapter is None:
        _warn_ssl_context(
            "requests.adapters.HTTPAdapter is missing; "
            "Requests default truststore verification may be degraded"
        )
        return
    orig_cert_verify = getattr(http_adapter, "cert_verify", None)
    if not callable(orig_cert_verify):
        _warn_ssl_context(
            "requests.adapters.HTTPAdapter.cert_verify is missing or not callable; "
            "Requests default truststore verification may be degraded"
        )
        return
    if getattr(orig_cert_verify, "_astrbot_windows_truststore_verify", None) is True:
        return

    @functools.wraps(orig_cert_verify)
    def guarded_cert_verify(
        self: object,
        conn: object,
        url: str,
        verify: object,
        cert: object,
    ) -> object:
        if (
            verify is True
            and isinstance(url, str)
            and url.lower().startswith("https")
            and _TRUSTSTORE_INJECTED
            and not _has_explicit_ssl_cert_env()
        ):
            # Validate client mTLS `cert` on an off-pool scratch object so the
            # live shared urllib3 connection pool never transiently sees
            # cert_reqs="CERT_NONE" (under concurrency or on missing-cert OSError).
            cert_file = _UNSET
            key_file = _UNSET
            if cert:
                scratch_conn = types.SimpleNamespace()
                orig_cert_verify(self, scratch_conn, url, False, cert)
                cert_file = getattr(scratch_conn, "cert_file", _UNSET)
                key_file = getattr(scratch_conn, "key_file", _UNSET)

            setattr(conn, "cert_reqs", "CERT_REQUIRED")
            setattr(conn, "ca_certs", None)
            setattr(conn, "ca_cert_dir", None)
            if cert_file is not _UNSET:
                setattr(conn, "cert_file", cert_file)
            if key_file is not _UNSET:
                setattr(conn, "key_file", key_file)
            return None
        return orig_cert_verify(self, conn, url, verify, cert)

    setattr(guarded_cert_verify, "_astrbot_windows_truststore_verify", True)
    setattr(guarded_cert_verify, "_astrbot_original_callable", orig_cert_verify)
    setattr(http_adapter, "cert_verify", guarded_cert_verify)


class _PostImportHookLoader:
    def __init__(
        self,
        loader: object,
        callback: object,
        finder: _DeferredSSLHookFinder,
    ) -> None:
        self._loader = loader
        self._callback = callback
        self._finder = finder

    def create_module(self, spec: object) -> object:
        create_fn = getattr(self._loader, "create_module", None)
        if callable(create_fn):
            return create_fn(spec)
        return None

    def exec_module(self, module: object) -> None:
        try:
            self._loader.exec_module(module)  # type: ignore[attr-defined]
        finally:
            try:
                setattr(module, "__loader__", self._loader)
                spec = getattr(module, "__spec__", None)
                if spec is not None:
                    spec.loader = self._loader
            except Exception:
                pass
        if self._finder._active and _TRUSTSTORE_INJECTED:
            self._callback(module)  # type: ignore[operator]

    def __getattr__(self, name: str) -> object:
        return getattr(self._loader, name)


class _DeferredSSLHookFinder:
    """PEP 451 meta_path post-import hook that attaches explicit-CA and
    Requests default-verify wrappers on demand if urllib3 or requests.adapters
    are imported after truststore injection (e.g. if truststore stops eagerly
    importing requests.adapters).
    """

    def __init__(self, target_callbacks: dict[str, object]) -> None:
        self._target_callbacks = target_callbacks
        self._active = True
        self._local = threading.local()

    def find_spec(
        self,
        fullname: str,
        path: object,
        target: object = None,
    ) -> object:
        if not self._active:
            return None
        callback = self._target_callbacks.get(fullname)
        if callback is None:
            return None
        if getattr(self._local, "in_progress", False):
            return None
        self._local.in_progress = True
        try:
            for finder in list(sys.meta_path):
                if finder is self:
                    continue
                find_spec_fn = getattr(finder, "find_spec", None)
                if not callable(find_spec_fn):
                    continue
                spec = find_spec_fn(fullname, path, target)
                if spec is not None:
                    loader = getattr(spec, "loader", None)
                    if loader is not None and callable(
                        getattr(loader, "exec_module", None)
                    ):
                        spec.loader = _PostImportHookLoader(
                            loader, callback, self
                        )
                    elif loader is not None:
                        _warn_ssl_context(
                            f"loader for {fullname} does not support exec_module; "
                            "deferred SSL hook was not attached"
                        )
                    return spec
            return None
        finally:
            self._local.in_progress = False


def _remove_deferred_ssl_import_hook(
    hook: object | None = None,
) -> None:
    global _DEFERRED_SSL_IMPORT_HOOK
    target = _DEFERRED_SSL_IMPORT_HOOK if hook is None else hook
    if target is None:
        return
    if hasattr(target, "_active"):
        setattr(target, "_active", False)
    try:
        sys.meta_path.remove(target)  # type: ignore[arg-type]
    except ValueError:
        pass
    if target is _DEFERRED_SSL_IMPORT_HOOK:
        _DEFERRED_SSL_IMPORT_HOOK = None


def _install_deferred_ssl_import_hook() -> None:
    global _DEFERRED_SSL_IMPORT_HOOK
    _remove_deferred_ssl_import_hook()
    finder = _DeferredSSLHookFinder(
        {
            "urllib3.util.ssl_": _patch_urllib3_ssl_module,
            "urllib3.connection": _patch_urllib3_connection_module,
            "requests.adapters": _patch_requests_default_verify_wrapper,
        }
    )
    _DEFERRED_SSL_IMPORT_HOOK = finder
    sys.meta_path.insert(0, finder)  # type: ignore[arg-type]


def _make_safe_client_ssl_context_class(
    orig_ssl_context: object,
    certifi_module: object = None,
) -> object:
    """Create an orig_ssl_context subclass whose SERVER_AUTH load_default_certs
    uses explicit SSL_CERT_FILE/SSL_CERT_DIR (or certifi) instead of entering
    CPython's Windows OpenSSL system-store loader.
    """
    if not isinstance(orig_ssl_context, type):
        return orig_ssl_context

    class _SafeWindowsClientSSLContext(orig_ssl_context):  # type: ignore[misc,valid-type]
        def load_default_certs(
            self, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
        ) -> None:
            if purpose == ssl.Purpose.SERVER_AUTH:
                env_cafile, env_capath = _get_explicit_ssl_cert_env()
                if env_cafile is not None or env_capath is not None:
                    self.load_verify_locations(
                        cafile=env_cafile, capath=env_capath
                    )
                    return None
                if certifi_module is not None:
                    self.load_verify_locations(cafile=certifi_module.where())
                    return None
            return super().load_default_certs(purpose)

    return _SafeWindowsClientSSLContext


def _make_client_only_ssl_context_class(
    orig_ssl_context: object,
    truststore_ssl_context: object = None,
    safe_client_ssl_context: object = None,
) -> type:
    """Create an ssl.SSLContext dispatcher that routes only PROTOCOL_TLS_CLIENT
    to truststore or the Windows-safe client subclass while keeping the original
    stdlib SSLContext for explicit-CA, server-side, and protocol-agnostic TLS
    contexts.

    Inheriting directly from orig_ssl_context.__bases__ (_ssl._SSLContext) rather
    than orig_ssl_context avoids RecursionError in stdlib ssl.SSLContext property
    setters that evaluate super(SSLContext, SSLContext) through module globals.
    """
    if not callable(orig_ssl_context):
        raise TypeError("ssl.SSLContext is not callable")
    if truststore_ssl_context is not None and not callable(truststore_ssl_context):
        raise TypeError("truststore.SSLContext is not callable")
    if safe_client_ssl_context is not None and not callable(safe_client_ssl_context):
        raise TypeError("safe client SSLContext is not callable")

    orig_is_type = isinstance(orig_ssl_context, type)
    bases = (
        orig_ssl_context.__bases__
        if orig_is_type and orig_ssl_context.__bases__
        else (object,)
    )
    base_meta = type(orig_ssl_context) if orig_is_type else type
    type_targets = tuple(
        cls
        for cls in (
            orig_ssl_context,
            truststore_ssl_context,
            safe_client_ssl_context,
        )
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
                force_original = (
                    getattr(_SSL_DISPATCH_STATE, "force_original_depth", 0) > 0
                )
                if (
                    not force_original
                    and protocol == ssl.PROTOCOL_TLS_CLIENT
                    and not args
                    and not kwargs
                ):
                    if (
                        truststore_ssl_context is not None
                        and not _has_explicit_ssl_cert_env()
                    ):
                        return truststore_ssl_context(protocol)
                    if safe_client_ssl_context is not None:
                        return safe_client_ssl_context(protocol)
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


def _sync_urllib3_ssl_context(
    dispatcher_cls: type,
    *replaceable_contexts: object,
) -> None:
    urllib3_ssl = sys.modules.get("urllib3.util.ssl_")
    if urllib3_ssl is None:
        return
    if not hasattr(urllib3_ssl, "SSLContext"):
        _warn_ssl_context(
            "urllib3.util.ssl_.SSLContext is missing; "
            "urllib3 client/server SSLContext dispatch may be degraded"
        )
        return
    current = getattr(urllib3_ssl, "SSLContext", None)
    if any(target is not None and current is target for target in replaceable_contexts):
        setattr(urllib3_ssl, "SSLContext", dispatcher_cls)


def _install_client_only_ssl_context(
    orig_ssl_context: object,
    truststore_module: object,
    certifi_module: object = None,
) -> None:
    truststore_ssl_context = getattr(truststore_module, "SSLContext", None)
    if not callable(truststore_ssl_context):
        raise AttributeError("truststore.SSLContext is not callable")
    safe_client_ssl_context = _make_safe_client_ssl_context_class(
        orig_ssl_context,
        certifi_module,
    )
    dispatcher_cls = _make_client_only_ssl_context_class(
        orig_ssl_context,
        truststore_ssl_context=truststore_ssl_context,
        safe_client_ssl_context=safe_client_ssl_context,
    )
    ssl.SSLContext = dispatcher_cls  # type: ignore[misc]
    _sync_urllib3_ssl_context(dispatcher_cls, orig_ssl_context, truststore_ssl_context)


def _install_safe_client_ssl_context(
    orig_ssl_context: object,
    certifi_module: object = None,
) -> None:
    if not isinstance(orig_ssl_context, type):
        return
    safe_client_ssl_context = _make_safe_client_ssl_context_class(
        orig_ssl_context,
        certifi_module,
    )
    dispatcher_cls = _make_client_only_ssl_context_class(
        orig_ssl_context,
        truststore_ssl_context=None,
        safe_client_ssl_context=safe_client_ssl_context,
    )
    ssl.SSLContext = dispatcher_cls  # type: ignore[misc]
    _sync_urllib3_ssl_context(dispatcher_cls, orig_ssl_context)


def _snapshot_ssl_injection_state(truststore_module: object) -> dict[str, object]:
    urllib3_ssl = sys.modules.get("urllib3.util.ssl_")
    urllib3_conn = sys.modules.get("urllib3.connection")
    requests_adapters = sys.modules.get("requests.adapters")
    http_adapter = (
        getattr(requests_adapters, "HTTPAdapter", None)
        if requests_adapters is not None
        else None
    )
    truststore_ctx_cls = getattr(truststore_module, "SSLContext", None)
    ssl_attrs = {attr: getattr(ssl, attr, _UNSET) for attr in _SSL_SNAPSHOT_ATTRS}
    truststore_ctx_attrs = (
        {
            attr: getattr(truststore_ctx_cls, attr, _UNSET)
            for attr in _TRUSTSTORE_PATCHED_ATTRS
        }
        if truststore_ctx_cls is not None
        else {}
    )
    return {
        "ssl_attrs": ssl_attrs,
        "ssl_context": ssl_attrs["SSLContext"],
        "urllib3_ssl_context": (
            getattr(urllib3_ssl, "SSLContext", _UNSET)
            if urllib3_ssl is not None
            else _UNSET
        ),
        "urllib3_ssl_wrap_socket": (
            getattr(urllib3_ssl, "ssl_wrap_socket", _UNSET)
            if urllib3_ssl is not None
            else _UNSET
        ),
        "urllib3_conn_ssl_wrap_and_match": (
            getattr(urllib3_conn, "_ssl_wrap_socket_and_match_hostname", _UNSET)
            if urllib3_conn is not None
            else _UNSET
        ),
        "urllib3_conn_ssl_wrap_socket": (
            getattr(urllib3_conn, "ssl_wrap_socket", _UNSET)
            if urllib3_conn is not None
            else _UNSET
        ),
        "requests_preloaded_ssl_context": (
            getattr(requests_adapters, "_preloaded_ssl_context", _UNSET)
            if requests_adapters is not None
            else _UNSET
        ),
        "requests_http_adapter_cert_verify": (
            getattr(http_adapter, "cert_verify", _UNSET)
            if http_adapter is not None
            else _UNSET
        ),
        "truststore_ctx_attrs": truststore_ctx_attrs,
        "orig_truststore_load_default_certs": _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS,
        "truststore_load_default_certs_guarded": _TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED,
        "deferred_ssl_import_hook": _DEFERRED_SSL_IMPORT_HOOK,
    }


def _restore_or_unwrap_attr(
    target: object,
    attr: str,
    saved_value: object,
) -> None:
    if saved_value is not _UNSET:
        if getattr(target, attr, _UNSET) is not saved_value:
            try:
                setattr(target, attr, saved_value)
            except Exception:
                pass
        return
    current = getattr(target, attr, None)
    original = getattr(current, "_astrbot_original_callable", _UNSET)
    if original is not _UNSET:
        try:
            setattr(target, attr, original)
        except Exception:
            pass


def _rollback_ssl_injection_state(
    snapshot: dict[str, object],
    truststore_module: object,
) -> None:
    global _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS
    global _TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED
    global _DEFERRED_SSL_IMPORT_HOOK

    saved_hook = snapshot.get("deferred_ssl_import_hook")
    if _DEFERRED_SSL_IMPORT_HOOK is not saved_hook:
        _remove_deferred_ssl_import_hook()
    _DEFERRED_SSL_IMPORT_HOOK = saved_hook

    extract_from_ssl = getattr(truststore_module, "extract_from_ssl", None)
    if callable(extract_from_ssl):
        try:
            extract_from_ssl()
        except Exception:
            pass

    ssl_attrs = snapshot.get("ssl_attrs")
    if isinstance(ssl_attrs, dict):
        for attr, saved_value in ssl_attrs.items():
            if saved_value is _UNSET:
                if hasattr(ssl, attr):
                    delattr(ssl, attr)
            else:
                setattr(ssl, attr, saved_value)
    pre_ssl_context = snapshot["ssl_context"]
    ssl.SSLContext = pre_ssl_context  # type: ignore[misc]

    urllib3_ssl = sys.modules.get("urllib3.util.ssl_")
    if urllib3_ssl is not None:
        if snapshot["urllib3_ssl_context"] is not _UNSET:
            setattr(urllib3_ssl, "SSLContext", snapshot["urllib3_ssl_context"])
        elif hasattr(urllib3_ssl, "SSLContext"):
            setattr(urllib3_ssl, "SSLContext", pre_ssl_context)
        _restore_or_unwrap_attr(
            urllib3_ssl, "ssl_wrap_socket", snapshot["urllib3_ssl_wrap_socket"]
        )

    urllib3_conn = sys.modules.get("urllib3.connection")
    if urllib3_conn is not None:
        _restore_or_unwrap_attr(
            urllib3_conn,
            "_ssl_wrap_socket_and_match_hostname",
            snapshot["urllib3_conn_ssl_wrap_and_match"],
        )
        _restore_or_unwrap_attr(
            urllib3_conn,
            "ssl_wrap_socket",
            snapshot["urllib3_conn_ssl_wrap_socket"],
        )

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
        http_adapter = getattr(requests_adapters, "HTTPAdapter", None)
        if http_adapter is not None:
            _restore_or_unwrap_attr(
                http_adapter,
                "cert_verify",
                snapshot.get("requests_http_adapter_cert_verify", _UNSET),
            )

    truststore_ctx_attrs = snapshot.get("truststore_ctx_attrs")
    if truststore_ctx_cls is not None and isinstance(truststore_ctx_attrs, dict):
        for attr, saved_value in truststore_ctx_attrs.items():
            _restore_or_unwrap_attr(truststore_ctx_cls, attr, saved_value)
    _ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = snapshot[
        "orig_truststore_load_default_certs"
    ]
    _TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = bool(
        snapshot.get("truststore_load_default_certs_guarded", False)
    )


def _create_truststore_default_server_auth_context() -> ssl.SSLContext:
    # Delegate to stdlib create_default_context when our SERVER_AUTH
    # load_default_certs guard is installed so future CPython TLS defaults
    # are inherited automatically without entering Windows' OpenSSL cert store.
    if (
        _ORIGINAL_CREATE_DEFAULT_CONTEXT is not None
        and _TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED
    ):
        return _ORIGINAL_CREATE_DEFAULT_CONTEXT(ssl.Purpose.SERVER_AUTH)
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
#    CA roots are honored, wrap ssl.create_default_context (and its
#    ssl._create_default_https_context alias) to forward those paths explicitly,
#    and guard direct client SSLContext.load_default_certs(SERVER_AUTH) calls so
#    libraries such as urllib3 load the configured paths without entering
#    CPython's OpenSSL Windows system-store loader.
# 2. Otherwise prefer truststore for default outbound client TLS contexts while
#    keeping the original stdlib ssl.SSLContext for explicit CA inputs
#    (cafile/capath/cadata or post-injection SSL_CERT_FILE/SSL_CERT_DIR) and
#    server-side TLS (such as the HTTPS dashboard), with a SERVER_AUTH
#    load_default_certs guard so callers (including aiohttp at import time)
#    never re-enter CPython's OpenSSL Windows system-store loader.
# 3. Roll back all pre-injection SSL hooks atomically and fall back to certifi
#    (covering create_default_context, _create_default_https_context, and direct
#    client SSLContext.load_default_certs) when truststore is unavailable or
#    fails and neither caller CA args nor SSL_CERT_FILE / SSL_CERT_DIR are set.
def configure_windows_safe_default_ssl_context() -> None:
    global _ORIGINAL_SSL_CONTEXT
    global _ORIGINAL_CREATE_DEFAULT_CONTEXT
    global _ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT
    global _TRUSTSTORE_INJECTED
    if sys.platform != "win32":
        return
    if _ORIGINAL_CREATE_DEFAULT_CONTEXT is not None:
        return

    try:
        import certifi
    except ImportError:
        certifi = None
    except Exception as exc:
        certifi = None
        print(
            f"[ssl-context] certifi import failed ({exc.__class__.__name__}: {exc})",
            file=sys.stderr,
        )

    has_explicit_ssl_cert_env = _has_explicit_ssl_cert_env()
    if not has_explicit_ssl_cert_env and not _TRUSTSTORE_INJECTED:
        try:
            import truststore
        except ImportError:
            truststore = None
        except Exception as exc:
            truststore = None
            print(
                f"[ssl-context] truststore import failed ({exc.__class__.__name__}: {exc}); falling back to certifi",
                file=sys.stderr,
            )

        if truststore is not None:
            snapshot = _snapshot_ssl_injection_state(truststore)
            try:
                truststore.inject_into_ssl()
                _patch_truststore_ssl_context_methods(truststore)
                _install_client_only_ssl_context(
                    snapshot["ssl_context"],
                    truststore,
                    certifi_module=certifi,
                )
                _patch_urllib3_explicit_ca_wrappers()
                _patch_requests_default_verify_wrapper()
                _install_deferred_ssl_import_hook()
            except Exception as exc:
                _rollback_ssl_injection_state(snapshot, truststore)
                print(
                    f"[ssl-context] truststore injection failed ({exc.__class__.__name__}: {exc}); falling back to certifi",
                    file=sys.stderr,
                )
            else:
                _ORIGINAL_SSL_CONTEXT = snapshot["ssl_context"]
                _TRUSTSTORE_INJECTED = True

    if not _TRUSTSTORE_INJECTED and certifi is None and not has_explicit_ssl_cert_env:
        print(
            "[ssl-context] certifi not available; skipping safe default context patch",
            file=sys.stderr,
        )
        return

    if not _TRUSTSTORE_INJECTED:
        _ORIGINAL_SSL_CONTEXT = ssl.SSLContext
        _install_safe_client_ssl_context(_ORIGINAL_SSL_CONTEXT, certifi)

    _ORIGINAL_CREATE_DEFAULT_CONTEXT = ssl.create_default_context
    _ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = getattr(
        ssl, "_create_default_https_context", None
    )

    # The launcher owns this process, so patching ssl globally is intentional.
    @functools.wraps(_ORIGINAL_CREATE_DEFAULT_CONTEXT)
    def create_default_context(
        purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH,
        *,
        cafile: str | None = None,
        capath: str | None = None,
        cadata: str | bytes | None = None,
    ) -> ssl.SSLContext:
        use_original_context = False
        if purpose == ssl.Purpose.SERVER_AUTH:
            # Explicit CA inputs (including httpx.Client()-backed SDKs such as
            # openai/anthropic that pass certifi.where() or custom contexts)
            # stay on stdlib SSL; set SSL_CERT_FILE/SSL_CERT_DIR to override.
            if cafile or capath or cadata:
                use_original_context = True
            else:
                env_cafile, env_capath = _get_explicit_ssl_cert_env()
                if env_cafile is not None or env_capath is not None:
                    cafile = env_cafile
                    capath = env_capath
                    use_original_context = True
                elif _TRUSTSTORE_INJECTED:
                    return _create_truststore_default_server_auth_context()
                elif certifi is not None:
                    cafile = certifi.where()
                    use_original_context = True

        if use_original_context:
            with _force_original_ssl_context():
                return _ORIGINAL_CREATE_DEFAULT_CONTEXT(
                    purpose,
                    cafile=cafile,
                    capath=capath,
                    cadata=cadata,
                )

        return _ORIGINAL_CREATE_DEFAULT_CONTEXT(
            purpose,
            cafile=cafile,
            capath=capath,
            cadata=cadata,
        )

    ssl.create_default_context = create_default_context
    if _ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT is _ORIGINAL_CREATE_DEFAULT_CONTEXT:
        ssl._create_default_https_context = create_default_context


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


def resolve_shutdown_event_name() -> str | None:
    raw = os.environ.get(SHUTDOWN_EVENT_ENV, "").strip()
    if not raw:
        return None
    return raw


def _raise_keyboard_interrupt_signal_handler(_signum: int, _frame: object) -> None:
    raise KeyboardInterrupt


def _install_windows_shutdown_signal_handler() -> None:
    sigbreak = getattr(signal, "SIGBREAK", None)
    if sigbreak is None:
        return
    try:
        if signal.getsignal(sigbreak) in (signal.SIG_DFL, signal.SIG_IGN):
            signal.signal(sigbreak, _raise_keyboard_interrupt_signal_handler)
    except Exception:
        pass


def _inject_main_thread_keyboard_interrupt() -> bool:
    main_tid = threading.main_thread().ident
    if main_tid is None:
        return False
    set_async_exc = ctypes.pythonapi.PyThreadState_SetAsyncExc
    set_async_exc.argtypes = [ctypes.c_ulong, ctypes.py_object]
    set_async_exc.restype = ctypes.c_int
    modified = set_async_exc(ctypes.c_ulong(main_tid), ctypes.py_object(KeyboardInterrupt))
    if modified == 1:
        return True
    if modified > 1:
        # Roll back if more than one thread state was unexpectedly modified.
        set_async_exc(ctypes.c_ulong(main_tid), ctypes.py_object())
    return False


def request_graceful_shutdown() -> None:
    _SHUTDOWN_REQUESTED.set()
    # Prefer an active callable signal handler: SIGINT first, then Windows SIGBREAK
    # (installed by this launcher on startup so SIG_IGN on SIGINT cannot block shutdown),
    # then a backend-installed callable SIGTERM handler.
    candidate_signals: list[int] = [signal.SIGINT]
    sigbreak = getattr(signal, "SIGBREAK", None)
    if sigbreak is not None:
        candidate_signals.append(sigbreak)
    sigterm = getattr(signal, "SIGTERM", None)
    if sigterm is not None:
        candidate_signals.append(sigterm)

    for signum in candidate_signals:
        try:
            handler = signal.getsignal(signum)
            if handler not in (signal.SIG_IGN, signal.SIG_DFL) and callable(handler):
                signal.raise_signal(signum)
                return
        except Exception:
            continue

    if _inject_main_thread_keyboard_interrupt():
        return
    _thread.interrupt_main()


def _open_windows_shutdown_event(event_name: str) -> tuple[object, int] | None:
    from ctypes import wintypes

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel32.OpenEventW.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.LPCWSTR]
    kernel32.OpenEventW.restype = wintypes.HANDLE
    kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
    kernel32.WaitForSingleObject.restype = wintypes.DWORD
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    kernel32.CloseHandle.restype = wintypes.BOOL

    handle = kernel32.OpenEventW(_WIN32_SYNCHRONIZE, False, event_name)
    if not handle:
        err = ctypes.get_last_error()
        print(
            f"[shutdown-watcher] failed to open shutdown event (winerror={err})",
            file=sys.stderr,
        )
        return None
    return kernel32, handle


def watch_windows_shutdown_event(
    event_name: str,
    stop_event: threading.Event,
    *,
    poll_timeout_ms: int = SHUTDOWN_EVENT_POLL_TIMEOUT_MS,
    on_shutdown=request_graceful_shutdown,
) -> None:
    opened = _open_windows_shutdown_event(event_name)
    if opened is None:
        return
    kernel32, handle = opened
    try:
        while not stop_event.is_set():
            wait_result = kernel32.WaitForSingleObject(handle, poll_timeout_ms)
            if wait_result == _WIN32_WAIT_OBJECT_0:
                on_shutdown()
                return
            if wait_result == _WIN32_WAIT_TIMEOUT:
                continue
            if wait_result == _WIN32_WAIT_FAILED:
                err = ctypes.get_last_error()
                print(
                    f"[shutdown-watcher] WaitForSingleObject failed (winerror={err})",
                    file=sys.stderr,
                )
            return
    finally:
        kernel32.CloseHandle(handle)


def start_windows_shutdown_watcher() -> None:
    if sys.platform != "win32":
        return
    event_name = resolve_shutdown_event_name()
    if event_name is None:
        return
    # Avoid leaking the desktop shutdown event name into plugin subprocesses.
    os.environ.pop(SHUTDOWN_EVENT_ENV, None)
    _install_windows_shutdown_signal_handler()

    stop_event = threading.Event()
    thread = threading.Thread(
        target=watch_windows_shutdown_event,
        args=(event_name, stop_event),
        name="astrbot-windows-shutdown-watcher",
        daemon=True,
    )

    def on_exit() -> None:
        stop_event.set()
        thread.join(timeout=SHUTDOWN_WATCHER_STOP_JOIN_TIMEOUT_SECONDS)

    thread.start()
    atexit.register(on_exit)


def configure_runtime_core_lock_path() -> None:
    lock_path = APP_DIR / "runtime-core-lock.json"
    if lock_path.is_file():
        os.environ.setdefault(RUNTIME_CORE_LOCK_ENV, str(lock_path))


def configure_windows_openblas() -> None:
    # NumPy and FAISS can each start an OpenBLAS pool at import time.
    # On Windows their per-thread buffers can commit several GiB before use.
    if sys.platform == "win32":
        os.environ.setdefault("OPENBLAS_NUM_THREADS", "1")


def main() -> None:
    configure_windows_openblas()
    _SHUTDOWN_REQUESTED.clear()
    configure_stdio_utf8()
    configure_windows_dll_search_path()
    preload_windows_runtime_dlls()
    configure_windows_safe_default_ssl_context()
    start_startup_heartbeat()
    try:
        start_windows_shutdown_watcher()
        configure_runtime_core_lock_path()

        sys.path.insert(0, str(APP_DIR))

        main_file = APP_DIR / "main.py"
        if not main_file.is_file():
            raise FileNotFoundError(f"Backend entrypoint not found: {main_file}")

        sys.argv[0] = str(main_file)
        runpy.run_path(str(main_file), run_name="__main__")
    except KeyboardInterrupt:
        if not _SHUTDOWN_REQUESTED.is_set():
            raise


if __name__ == "__main__":
    main()
