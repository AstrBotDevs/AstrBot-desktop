import builtins
import contextlib
import http.client
import importlib
import importlib.util
import io
import socket
import ssl
import subprocess
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

_HAS_REAL_TRUSTSTORE = importlib.util.find_spec("truststore") is not None
_HAS_REAL_URLLIB3 = importlib.util.find_spec("urllib3") is not None
_HAS_REAL_REQUESTS = importlib.util.find_spec("requests") is not None

# Minimal synthetic self-signed public CA certificate (CN=AstrBot Test CA) for
# real OpenSSL load_verify_locations tests without external package dependencies.
TEST_CA_PEM = (
    "-----BEGIN CERTIFICATE-----\n"
    "MIIBODCB3qADAgECAgEBMAoGCCqGSM49BAMCMBoxGDAWBgNVBAMMD0FzdHJCb3Qg\n"
    "VGVzdCBDQTAgFw0yMDAxMDEwMDAwMDBaGA8yMDk5MDEwMTAwMDAwMFowGjEYMBYG\n"
    "A1UEAwwPQXN0ckJvdCBUZXN0IENBMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE\n"
    "yIJNYqW9LpWH9j8RLiKy2UOkDwUvPi2oldFnRslFxH7YLAJc7ZNRnngnrEM9psaf\n"
    "VLbf3sE1f0G9UCFjuFQy+6MTMBEwDwYDVR0TAQH/BAUwAwEB/zAKBggqhkjOPQQD\n"
    "AgNJADBGAiEAojLMoHV2bT/7yLlJCfjY0tGOOBuAod0BCTfekvTqILECIQCWtUBt\n"
    "UaWSZC+WXrPB5GfAQcmAXJqYYMbJLUjsz7SgaQ==\n"
    "-----END CERTIFICATE-----\n"
)


MODULE_PATH = Path(__file__).with_name("launch_backend.py")
SPEC = importlib.util.spec_from_file_location("launch_backend_under_test", MODULE_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError(f"Cannot load launch_backend module from {MODULE_PATH}")
launch_backend = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(launch_backend)


class OpenBLASTests(unittest.TestCase):
    def test_thread_default_is_windows_only_and_respects_explicit_settings(self):
        for platform, configured, expected in (
            ("win32", None, "1"),
            ("win32", "4", "4"),
            ("linux", None, None),
        ):
            with (
                self.subTest(platform=platform, configured=configured),
                mock.patch.object(launch_backend.sys, "platform", platform),
                mock.patch.dict(launch_backend.os.environ) as env,
            ):
                env.pop("OPENBLAS_NUM_THREADS", None)
                if configured is not None:
                    env["OPENBLAS_NUM_THREADS"] = configured
                launch_backend.configure_windows_openblas()
                self.assertEqual(env.get("OPENBLAS_NUM_THREADS"), expected)


class StartupHeartbeatTests(unittest.TestCase):
    def setUp(self) -> None:
        saved_ssl_attrs = {
            attr: getattr(ssl, attr, launch_backend._UNSET)
            for attr in launch_backend._SSL_SNAPSHOT_ATTRS
        }
        urllib3_ssl = sys.modules.get("urllib3.util.ssl_")
        saved_urllib3_ssl_context = (
            getattr(urllib3_ssl, "SSLContext", launch_backend._UNSET)
            if urllib3_ssl is not None
            else launch_backend._UNSET
        )
        saved_urllib3_ssl_wrap_socket = (
            getattr(urllib3_ssl, "ssl_wrap_socket", launch_backend._UNSET)
            if urllib3_ssl is not None
            else launch_backend._UNSET
        )
        urllib3_conn = sys.modules.get("urllib3.connection")
        saved_urllib3_conn_match = (
            getattr(
                urllib3_conn,
                "_ssl_wrap_socket_and_match_hostname",
                launch_backend._UNSET,
            )
            if urllib3_conn is not None
            else launch_backend._UNSET
        )
        saved_urllib3_conn_wrap = (
            getattr(urllib3_conn, "ssl_wrap_socket", launch_backend._UNSET)
            if urllib3_conn is not None
            else launch_backend._UNSET
        )
        requests_adapters = sys.modules.get("requests.adapters")
        saved_requests_preloaded = (
            getattr(requests_adapters, "_preloaded_ssl_context", launch_backend._UNSET)
            if requests_adapters is not None
            else launch_backend._UNSET
        )
        requests_http_adapter = (
            getattr(requests_adapters, "HTTPAdapter", None)
            if requests_adapters is not None
            else None
        )
        saved_requests_cert_verify = (
            getattr(requests_http_adapter, "cert_verify", launch_backend._UNSET)
            if requests_http_adapter is not None
            else launch_backend._UNSET
        )
        truststore_mod = sys.modules.get("truststore")
        truststore_ctx_cls = (
            getattr(truststore_mod, "SSLContext", None)
            if truststore_mod is not None
            else None
        )
        saved_truststore_ctx_attrs = (
            {
                attr: getattr(truststore_ctx_cls, attr, launch_backend._UNSET)
                for attr in launch_backend._TRUSTSTORE_PATCHED_ATTRS
            }
            if truststore_ctx_cls is not None
            else {}
        )

        def restore_ssl_state() -> None:
            for attr, value in saved_ssl_attrs.items():
                if value is launch_backend._UNSET:
                    if hasattr(ssl, attr):
                        delattr(ssl, attr)
                else:
                    setattr(ssl, attr, value)

            cur_urllib3_ssl = sys.modules.get("urllib3.util.ssl_")
            if cur_urllib3_ssl is not None and saved_urllib3_ssl_context is not launch_backend._UNSET:
                setattr(cur_urllib3_ssl, "SSLContext", saved_urllib3_ssl_context)
            elif cur_urllib3_ssl is not None and hasattr(cur_urllib3_ssl, "SSLContext"):
                setattr(cur_urllib3_ssl, "SSLContext", saved_ssl_attrs["SSLContext"])
            if cur_urllib3_ssl is not None:
                launch_backend._restore_or_unwrap_attr(
                    cur_urllib3_ssl, "ssl_wrap_socket", saved_urllib3_ssl_wrap_socket
                )

            cur_urllib3_conn = sys.modules.get("urllib3.connection")
            if cur_urllib3_conn is not None:
                launch_backend._restore_or_unwrap_attr(
                    cur_urllib3_conn,
                    "_ssl_wrap_socket_and_match_hostname",
                    saved_urllib3_conn_match,
                )
                launch_backend._restore_or_unwrap_attr(
                    cur_urllib3_conn,
                    "ssl_wrap_socket",
                    saved_urllib3_conn_wrap,
                )

            cur_requests_adapters = sys.modules.get("requests.adapters")
            if (
                cur_requests_adapters is not None
                and saved_requests_preloaded is not launch_backend._UNSET
            ):
                setattr(
                    cur_requests_adapters,
                    "_preloaded_ssl_context",
                    saved_requests_preloaded,
                )
            cur_requests_http_adapter = (
                getattr(cur_requests_adapters, "HTTPAdapter", None)
                if cur_requests_adapters is not None
                else None
            )
            if cur_requests_http_adapter is not None:
                launch_backend._restore_or_unwrap_attr(
                    cur_requests_http_adapter,
                    "cert_verify",
                    saved_requests_cert_verify,
                )

            cur_truststore_mod = sys.modules.get("truststore")
            cur_truststore_ctx_cls = (
                getattr(cur_truststore_mod, "SSLContext", None)
                if cur_truststore_mod is not None
                else None
            )
            if cur_truststore_ctx_cls is not None:
                for attr in launch_backend._TRUSTSTORE_PATCHED_ATTRS:
                    saved_val = saved_truststore_ctx_attrs.get(
                        attr, launch_backend._UNSET
                    )
                    launch_backend._restore_or_unwrap_attr(
                        cur_truststore_ctx_cls, attr, saved_val
                    )

            launch_backend._remove_deferred_ssl_import_hook()
            launch_backend._WARNED_INVALID_SSL_CERT_ENVS.clear()
            launch_backend._ORIGINAL_SSL_CONTEXT = None
            launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
            launch_backend._ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
            launch_backend._ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = None
            launch_backend._TRUSTSTORE_INJECTED = False
            launch_backend._TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = False
            launch_backend._SSL_DISPATCH_STATE.force_original_depth = 0

        self.addCleanup(restore_ssl_state)
        launch_backend._remove_deferred_ssl_import_hook()
        launch_backend._WARNED_INVALID_SSL_CERT_ENVS.clear()
        launch_backend._ORIGINAL_SSL_CONTEXT = None
        launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
        launch_backend._ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
        launch_backend._ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = None
        launch_backend._TRUSTSTORE_INJECTED = False
        launch_backend._TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = False
        launch_backend._SSL_DISPATCH_STATE.force_original_depth = 0

    def test_windows_ssl_context_patch_uses_certifi_with_original_context(self) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_certifi = mock.Mock()
        fake_certifi.where.return_value = "certifi.pem"

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.ssl,
                    "create_default_context",
                    original_create_default_context,
                ):
                    with mock.patch.dict(
                        "sys.modules", {"truststore": None, "certifi": fake_certifi}
                    ):
                        launch_backend.configure_windows_safe_default_ssl_context()
                        patched_context = launch_backend.ssl.create_default_context()

        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile="certifi.pem",
            capath=None,
            cadata=None,
        )

    def test_windows_ssl_context_patch_preserves_client_auth_defaults(self) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_certifi = mock.Mock()

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.object(
                launch_backend.ssl,
                "create_default_context",
                original_create_default_context,
            ):
                with mock.patch.dict(
                    "sys.modules", {"truststore": None, "certifi": fake_certifi}
                ):
                    launch_backend.configure_windows_safe_default_ssl_context()
                    patched_context = launch_backend.ssl.create_default_context(
                        ssl.Purpose.CLIENT_AUTH
                    )

        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.CLIENT_AUTH,
            cafile=None,
            capath=None,
            cadata=None,
        )
        fake_certifi.where.assert_not_called()

    def test_windows_ssl_context_patch_passes_explicit_ca_parameters(self) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_certifi = mock.Mock()

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.object(
                launch_backend.ssl,
                "create_default_context",
                original_create_default_context,
            ):
                with mock.patch.dict(
                    "sys.modules", {"truststore": None, "certifi": fake_certifi}
                ):
                    launch_backend.configure_windows_safe_default_ssl_context()
                    patched_context = launch_backend.ssl.create_default_context(
                        cafile="custom.pem",
                        capath=None,
                        cadata=b"custom-ca",
                    )

        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile="custom.pem",
            capath=None,
            cadata=b"custom-ca",
        )
        fake_certifi.where.assert_not_called()

    def test_non_windows_ssl_context_not_patched(self) -> None:
        original_create_default_context = launch_backend.ssl.create_default_context
        fake_truststore = mock.Mock()

        with mock.patch.object(launch_backend.sys, "platform", "linux"):
            with mock.patch.dict("sys.modules", {"truststore": fake_truststore}):
                launch_backend.configure_windows_safe_default_ssl_context()

        self.assertIs(
            launch_backend.ssl.create_default_context, original_create_default_context
        )
        fake_truststore.inject_into_ssl.assert_not_called()

    def test_windows_ssl_context_patch_is_idempotent(self) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_certifi = mock.Mock()
        fake_certifi.where.return_value = "certifi.pem"

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.object(
                launch_backend.ssl,
                "create_default_context",
                original_create_default_context,
            ):
                with mock.patch.dict(
                    "sys.modules", {"truststore": None, "certifi": fake_certifi}
                ):
                    launch_backend.configure_windows_safe_default_ssl_context()
                    first_patched = launch_backend.ssl.create_default_context
                    launch_backend.configure_windows_safe_default_ssl_context()
                    second_patched = launch_backend.ssl.create_default_context

        self.assertIs(first_patched, second_patched)
        self.assertIsNotNone(launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT)

    def test_windows_ssl_context_patch_handles_certifi_import_error(self) -> None:
        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.dict(
                    "sys.modules", {"truststore": None, "certifi": None}
                ):
                    original = launch_backend.ssl.create_default_context
                    launch_backend.configure_windows_safe_default_ssl_context()
                    self.assertIs(launch_backend.ssl.create_default_context, original)

    def test_windows_ssl_context_prefers_truststore_and_is_idempotent(self) -> None:
        orig_load_default_certs = mock.Mock()
        created_truststore_protocols: list[object] = []
        created_orig_protocols: list[object] = []

        class FakeOrigSSLContext:
            def __init__(self, protocol: object = None) -> None:
                created_orig_protocols.append(protocol)
                self.protocol = protocol

        class FakeTruststoreSSLContext(FakeOrigSSLContext):
            load_default_certs = orig_load_default_certs

            def __init__(self, protocol: object = None) -> None:
                created_truststore_protocols.append(protocol)
                self.protocol = protocol
                self.verify_mode = ssl.CERT_NONE
                self.check_hostname = False
                self.verify_flags = 0

        def fake_inject_into_ssl() -> None:
            launch_backend.ssl.SSLContext = FakeTruststoreSSLContext

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(side_effect=fake_inject_into_ssl),
        )
        fake_certifi = mock.Mock()
        original_create_default_context = mock.Mock(
            wraps=ssl.create_default_context
        )

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.ssl,
                    "create_default_context",
                    original_create_default_context,
                ):
                    with mock.patch.object(
                        launch_backend.ssl, "SSLContext", FakeOrigSSLContext
                    ):
                        with mock.patch.dict(
                            "sys.modules",
                            {"truststore": fake_truststore, "certifi": fake_certifi},
                        ):
                            launch_backend.configure_windows_safe_default_ssl_context()
                            first_patched = launch_backend.ssl.create_default_context
                            launch_backend.configure_windows_safe_default_ssl_context()
                            second_patched = launch_backend.ssl.create_default_context
                            ctx = launch_backend.ssl.create_default_context()

                            # Guarded truststore.SSLContext.load_default_certs skips SERVER_AUTH
                            # (avoiding CPython OpenSSL Windows system-store load) while keeping
                            # CLIENT_AUTH intact.
                            ctx.load_default_certs(ssl.Purpose.SERVER_AUTH)
                            orig_load_default_certs.assert_not_called()
                            ctx.load_default_certs(ssl.Purpose.CLIENT_AUTH)
                            orig_load_default_certs.assert_called_once_with(
                                ctx, ssl.Purpose.CLIENT_AUTH
                            )

        fake_truststore.inject_into_ssl.assert_called_once_with()
        self.assertTrue(launch_backend._TRUSTSTORE_INJECTED)
        self.assertTrue(launch_backend._TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED)
        self.assertIs(first_patched, second_patched)
        self.assertIsNotNone(launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT)
        self.assertIs(type(ctx), FakeTruststoreSSLContext)
        self.assertEqual(created_truststore_protocols, [ssl.PROTOCOL_TLS_CLIENT])
        self.assertEqual(created_orig_protocols, [])
        self.assertEqual(ctx.verify_mode, ssl.CERT_REQUIRED)
        self.assertTrue(ctx.check_hostname)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH
        )
        fake_certifi.where.assert_not_called()

    def test_windows_ssl_context_keeps_original_ssl_context_for_server_tls(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext
        orig_create_default_context = ssl.create_default_context
        orig_ts_load = mock.Mock()

        class FakeTruststoreSSLContext(orig_ssl_context):
            def __init__(self, protocol: object = ssl.PROTOCOL_TLS_CLIENT) -> None:
                self._protocol = protocol

            load_default_certs = orig_ts_load

        def fake_inject_into_ssl() -> None:
            launch_backend.ssl.SSLContext = FakeTruststoreSSLContext

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(side_effect=fake_inject_into_ssl),
        )

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.ssl,
                    "create_default_context",
                    orig_create_default_context,
                ):
                    with mock.patch.object(
                        launch_backend.ssl, "SSLContext", orig_ssl_context
                    ):
                        with mock.patch.dict(
                            "sys.modules",
                            {"truststore": fake_truststore, "certifi": None},
                        ):
                            launch_backend.configure_windows_safe_default_ssl_context()

                            # Server-side TLS contexts must use the original stdlib SSLContext,
                            # never truststore.SSLContext, and stdlib property setters must not
                            # recurse through super(SSLContext, SSLContext).
                            server_from_default = (
                                launch_backend.ssl.create_default_context(
                                    ssl.Purpose.CLIENT_AUTH
                                )
                            )
                            server_direct = launch_backend.ssl.SSLContext(
                                ssl.PROTOCOL_TLS_SERVER
                            )
                            server_kw = launch_backend.ssl.SSLContext(
                                protocol=ssl.PROTOCOL_TLS_SERVER
                            )
                            server_from_default.minimum_version = ssl.TLSVersion.TLSv1_2
                            server_from_default.options |= ssl.OP_NO_COMPRESSION
                            server_from_default.verify_mode = ssl.CERT_NONE

                            # Subclassing ssl.SSLContext after patching must also keep working.
                            class CustomServerContext(launch_backend.ssl.SSLContext):
                                pass

                            custom_ctx = CustomServerContext(ssl.PROTOCOL_TLS_SERVER)
                            custom_ctx.minimum_version = ssl.TLSVersion.TLSv1_2

                            # Outbound client TLS contexts must use truststore.SSLContext.
                            client_from_default = (
                                launch_backend.ssl.create_default_context()
                            )
                            client_direct = launch_backend.ssl.SSLContext(
                                ssl.PROTOCOL_TLS_CLIENT
                            )
                            client_kw = launch_backend.ssl.SSLContext(
                                protocol=ssl.PROTOCOL_TLS_CLIENT
                            )

                            # isinstance / issubclass checks work for both original and truststore.
                            for ctx in (
                                server_from_default,
                                server_direct,
                                server_kw,
                                custom_ctx,
                                client_from_default,
                                client_direct,
                                client_kw,
                            ):
                                self.assertIsInstance(ctx, launch_backend.ssl.SSLContext)
                            self.assertTrue(
                                issubclass(orig_ssl_context, launch_backend.ssl.SSLContext)
                            )
                            self.assertTrue(
                                issubclass(
                                    FakeTruststoreSSLContext,
                                    launch_backend.ssl.SSLContext,
                                )
                            )
                            self.assertTrue(
                                issubclass(
                                    CustomServerContext, launch_backend.ssl.SSLContext
                                )
                            )

        for server_ctx in (server_from_default, server_direct, server_kw):
            self.assertIs(type(server_ctx), orig_ssl_context)
            self.assertNotIsInstance(server_ctx, FakeTruststoreSSLContext)
        self.assertIs(type(custom_ctx), CustomServerContext)
        self.assertNotIsInstance(custom_ctx, FakeTruststoreSSLContext)

        for client_ctx in (client_from_default, client_direct, client_kw):
            self.assertIs(type(client_ctx), FakeTruststoreSSLContext)
        orig_ts_load.assert_not_called()

    def test_windows_ssl_context_truststore_path_still_forwards_explicit_ca_and_client_auth(
        self,
    ) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_truststore = types.SimpleNamespace(
            SSLContext=type(
                "FakeTruststoreSSLContext",
                (),
                {
                    "load_default_certs": lambda self, purpose=ssl.Purpose.SERVER_AUTH: None
                },
            ),
            inject_into_ssl=mock.Mock(),
        )

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.ssl,
                    "create_default_context",
                    original_create_default_context,
                ):
                    with mock.patch.object(
                        launch_backend.ssl, "SSLContext", ssl.SSLContext
                    ):
                        with mock.patch.dict(
                            "sys.modules",
                            {"truststore": fake_truststore, "certifi": None},
                        ):
                            launch_backend.configure_windows_safe_default_ssl_context()
                            explicit_ctx = launch_backend.ssl.create_default_context(
                                cafile="custom.pem"
                            )
                            client_ctx = launch_backend.ssl.create_default_context(
                                ssl.Purpose.CLIENT_AUTH
                            )

        self.assertIs(explicit_ctx, sentinel_context)
        self.assertIs(client_ctx, sentinel_context)
        self.assertEqual(
            original_create_default_context.call_args_list,
            [
                mock.call(
                    ssl.Purpose.SERVER_AUTH,
                    cafile="custom.pem",
                    capath=None,
                    cadata=None,
                ),
                mock.call(
                    ssl.Purpose.CLIENT_AUTH,
                    cafile=None,
                    capath=None,
                    cadata=None,
                ),
            ],
        )

    def test_windows_ssl_context_skips_truststore_when_ssl_cert_env_set(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "custom-bundle.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")
            ca_dir = Path(temp_dir) / "certs"
            ca_dir.mkdir()

            for env_patch, expected_cafile, expected_capath in (
                (
                    {"SSL_CERT_FILE": str(ca_file), "SSL_CERT_DIR": ""},
                    str(ca_file),
                    None,
                ),
                (
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": str(ca_dir)},
                    None,
                    str(ca_dir),
                ),
                (
                    {"SSL_CERT_FILE": str(ca_file), "SSL_CERT_DIR": str(ca_dir)},
                    str(ca_file),
                    str(ca_dir),
                ),
                (
                    {"SSL_CERT_FILE": f"  {ca_file}  ", "SSL_CERT_DIR": ""},
                    str(ca_file),
                    None,
                ),
                (
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": f"  {ca_dir}  "},
                    None,
                    str(ca_dir),
                ),
            ):
                with self.subTest(env_patch=env_patch):
                    launch_backend._ORIGINAL_SSL_CONTEXT = None
                    launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
                    launch_backend._TRUSTSTORE_INJECTED = False
                    launch_backend._WARNED_INVALID_SSL_CERT_ENVS.clear()
                    sentinel_context = mock.Mock(spec=ssl.SSLContext)
                    original_create_default_context = mock.Mock(
                        return_value=sentinel_context
                    )
                    fake_truststore = mock.Mock()
                    fake_certifi = mock.Mock()

                    with mock.patch.object(launch_backend.sys, "platform", "win32"):
                        with mock.patch.dict(
                            launch_backend.os.environ, env_patch, clear=False
                        ):
                            with mock.patch.object(
                                launch_backend.ssl,
                                "create_default_context",
                                original_create_default_context,
                            ):
                                with mock.patch.dict(
                                    "sys.modules",
                                    {
                                        "truststore": fake_truststore,
                                        "certifi": fake_certifi,
                                    },
                                ):
                                    launch_backend.configure_windows_safe_default_ssl_context()
                                    patched_context = (
                                        launch_backend.ssl.create_default_context()
                                    )

                    fake_truststore.inject_into_ssl.assert_not_called()
                    self.assertFalse(launch_backend._TRUSTSTORE_INJECTED)
                    self.assertIs(patched_context, sentinel_context)
                    original_create_default_context.assert_called_once_with(
                        ssl.Purpose.SERVER_AUTH,
                        cafile=expected_cafile,
                        capath=expected_capath,
                        cadata=None,
                    )
                    fake_certifi.where.assert_not_called()

    def test_windows_ssl_context_ignores_nonexistent_or_whitespace_ssl_cert_env_with_warning(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext

        class FakeTruststoreSSLContext(orig_ssl_context):
            def __init__(self, protocol: object = ssl.PROTOCOL_TLS_CLIENT) -> None:
                self._protocol = protocol

            def load_default_certs(
                self, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
            ) -> None:
                return None

        with tempfile.TemporaryDirectory() as temp_dir:
            valid_ca_file = Path(temp_dir) / "valid-ca.pem"
            valid_ca_file.write_text(TEST_CA_PEM, encoding="ascii")
            missing_ca_file = str(Path(temp_dir) / "nonexistent-ca.pem")
            missing_ca_dir = str(Path(temp_dir) / "nonexistent-certs")

            # 1. Stale/whitespace SSL_CERT_FILE and stale SSL_CERT_DIR do not crash
            #    startup or context creation, warn once per unique invalid value,
            #    and fall back to truststore.
            for env_patch, expected_warning in (
                (
                    {"SSL_CERT_FILE": missing_ca_file, "SSL_CERT_DIR": ""},
                    f"ignoring SSL_CERT_FILE={missing_ca_file!r} because the file does not exist",
                ),
                (
                    {"SSL_CERT_FILE": "   ", "SSL_CERT_DIR": ""},
                    "ignoring SSL_CERT_FILE='   ' because the file does not exist",
                ),
                (
                    {"SSL_CERT_FILE": temp_dir, "SSL_CERT_DIR": ""},
                    f"ignoring SSL_CERT_FILE={temp_dir!r} because the file does not exist",
                ),
                (
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": missing_ca_dir},
                    f"ignoring SSL_CERT_DIR={missing_ca_dir!r} because the directory does not exist",
                ),
                (
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": str(valid_ca_file)},
                    f"ignoring SSL_CERT_DIR={str(valid_ca_file)!r} because the directory does not exist",
                ),
            ):
                with self.subTest(case="truststore_startup", env_patch=env_patch):
                    ssl.SSLContext = orig_ssl_context
                    ssl.create_default_context = (
                        launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT
                        or ssl.create_default_context
                    )
                    ssl._create_default_https_context = ssl.create_default_context
                    launch_backend._remove_deferred_ssl_import_hook()
                    launch_backend._WARNED_INVALID_SSL_CERT_ENVS.clear()
                    launch_backend._ORIGINAL_SSL_CONTEXT = None
                    launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
                    launch_backend._ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
                    launch_backend._TRUSTSTORE_INJECTED = False
                    launch_backend._TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = False

                    fake_truststore = types.SimpleNamespace(
                        SSLContext=FakeTruststoreSSLContext,
                        inject_into_ssl=mock.Mock(
                            side_effect=lambda: setattr(
                                launch_backend.ssl, "SSLContext", FakeTruststoreSSLContext
                            )
                        ),
                    )
                    stderr_buf = io.StringIO()
                    with (
                        mock.patch.object(launch_backend.sys, "platform", "win32"),
                        mock.patch.dict(
                            launch_backend.os.environ, env_patch, clear=False
                        ),
                        mock.patch.dict(
                            "sys.modules",
                            {"truststore": fake_truststore, "certifi": None},
                        ),
                        mock.patch.object(
                            orig_ssl_context,
                            "load_default_certs",
                            autospec=True,
                            return_value=None,
                        ) as load_default_spy,
                        contextlib.redirect_stderr(stderr_buf),
                    ):
                        launch_backend.configure_windows_safe_default_ssl_context()
                        ctx1 = ssl.create_default_context()
                        ctx2 = ssl.create_default_context()
                        https_conn = http.client.HTTPSConnection("localhost")

                    self.assertTrue(launch_backend._TRUSTSTORE_INJECTED)
                    self.assertIs(type(ctx1), FakeTruststoreSSLContext)
                    self.assertIs(type(ctx2), FakeTruststoreSSLContext)
                    self.assertIs(type(https_conn._context), FakeTruststoreSSLContext)
                    load_default_spy.assert_not_called()
                    stderr_text = stderr_buf.getvalue()
                    self.assertIn(expected_warning, stderr_text)
                    self.assertEqual(stderr_text.count(expected_warning), 1)

            # 2. Without truststore, stale SSL_CERT_FILE/SSL_CERT_DIR fall back cleanly
            #    to certifi (non-empty CA store, no FileNotFoundError and no 0-CA context).
            ssl.SSLContext = orig_ssl_context
            ssl.create_default_context = (
                launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT
                or ssl.create_default_context
            )
            ssl._create_default_https_context = ssl.create_default_context
            launch_backend._remove_deferred_ssl_import_hook()
            launch_backend._WARNED_INVALID_SSL_CERT_ENVS.clear()
            launch_backend._ORIGINAL_SSL_CONTEXT = None
            launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
            launch_backend._ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
            launch_backend._TRUSTSTORE_INJECTED = False
            launch_backend._TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = False

            fake_certifi = mock.Mock()
            fake_certifi.where.return_value = str(valid_ca_file)
            stderr_certifi = io.StringIO()
            with (
                mock.patch.object(launch_backend.sys, "platform", "win32"),
                mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": missing_ca_file, "SSL_CERT_DIR": missing_ca_dir},
                    clear=False,
                ),
                mock.patch.dict(
                    "sys.modules", {"truststore": None, "certifi": fake_certifi}
                ),
                mock.patch.object(
                    orig_ssl_context,
                    "load_default_certs",
                    autospec=True,
                    return_value=None,
                ) as load_default_spy,
                contextlib.redirect_stderr(stderr_certifi),
            ):
                launch_backend.configure_windows_safe_default_ssl_context()
                certifi_ctx = ssl.create_default_context()
                direct_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                direct_ctx.load_default_certs()

            self.assertFalse(launch_backend._TRUSTSTORE_INJECTED)
            self.assertEqual(certifi_ctx.cert_store_stats()["x509_ca"], 1)
            self.assertEqual(direct_ctx.cert_store_stats()["x509_ca"], 1)
            load_default_spy.assert_not_called()
            self.assertIn("ignoring SSL_CERT_FILE=", stderr_certifi.getvalue())
            self.assertIn("ignoring SSL_CERT_DIR=", stderr_certifi.getvalue())

            # 3. Mixed valid SSL_CERT_FILE + nonexistent SSL_CERT_DIR warns on the bad dir
            #    and still loads the valid CA file cleanly.
            ssl.SSLContext = orig_ssl_context
            ssl.create_default_context = (
                launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT
                or ssl.create_default_context
            )
            ssl._create_default_https_context = ssl.create_default_context
            launch_backend._remove_deferred_ssl_import_hook()
            launch_backend._WARNED_INVALID_SSL_CERT_ENVS.clear()
            launch_backend._ORIGINAL_SSL_CONTEXT = None
            launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
            launch_backend._ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
            launch_backend._TRUSTSTORE_INJECTED = False
            launch_backend._TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = False

            stderr_mixed = io.StringIO()
            with (
                mock.patch.object(launch_backend.sys, "platform", "win32"),
                mock.patch.dict(
                    launch_backend.os.environ,
                    {
                        "SSL_CERT_FILE": str(valid_ca_file),
                        "SSL_CERT_DIR": missing_ca_dir,
                    },
                    clear=False,
                ),
                mock.patch.dict(
                    "sys.modules", {"truststore": None, "certifi": None}
                ),
                contextlib.redirect_stderr(stderr_mixed),
            ):
                launch_backend.configure_windows_safe_default_ssl_context()
                mixed_ctx = ssl.create_default_context()

            self.assertEqual(mixed_ctx.cert_store_stats()["x509_ca"], 1)
            self.assertIn("ignoring SSL_CERT_DIR=", stderr_mixed.getvalue())
            self.assertNotIn("ignoring SSL_CERT_FILE=", stderr_mixed.getvalue())

    def test_windows_ssl_context_falls_back_to_certifi_when_truststore_fails(
        self,
    ) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_truststore = mock.Mock()
        fake_truststore.inject_into_ssl.side_effect = RuntimeError("inject failed")
        fake_certifi = mock.Mock()
        fake_certifi.where.return_value = "certifi.pem"

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.ssl,
                    "create_default_context",
                    original_create_default_context,
                ):
                    with mock.patch.dict(
                        "sys.modules",
                        {"truststore": fake_truststore, "certifi": fake_certifi},
                    ):
                        launch_backend.configure_windows_safe_default_ssl_context()
                        patched_context = launch_backend.ssl.create_default_context()

        self.assertFalse(launch_backend._TRUSTSTORE_INJECTED)
        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile="certifi.pem",
            capath=None,
            cadata=None,
        )

    def test_windows_ssl_context_rolls_back_partial_truststore_injection_on_failure(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext
        pre_urllib3_ssl_context = type("PreUrllib3SSLContext", (), {})
        pre_requests_context = object()
        pre_stdlib_context = ssl._create_stdlib_context
        pre_unverified_context = ssl._create_unverified_context
        stale_create_default_context = mock.Mock(
            side_effect=AssertionError("stale truststore create_default_context hook")
        )
        stale_https_context = mock.Mock(
            side_effect=AssertionError("stale truststore https context hook")
        )
        stale_stdlib_context = mock.Mock(
            side_effect=AssertionError("stale truststore stdlib context hook")
        )
        stale_unverified_context = mock.Mock(
            side_effect=AssertionError("stale truststore unverified context hook")
        )

        class FakeTruststoreSSLContext:
            def __init__(self, protocol: object = None) -> None:
                self.protocol = protocol

            def load_default_certs(
                self, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
            ) -> None:
                return None

        fake_urllib3_ssl = types.SimpleNamespace(SSLContext=pre_urllib3_ssl_context)
        fake_requests_adapters = types.SimpleNamespace(
            _preloaded_ssl_context=pre_requests_context
        )

        def partially_mutating_inject() -> None:
            launch_backend.ssl.SSLContext = FakeTruststoreSSLContext
            launch_backend.ssl.create_default_context = stale_create_default_context
            launch_backend.ssl._create_default_https_context = stale_https_context
            launch_backend.ssl._create_stdlib_context = stale_stdlib_context
            launch_backend.ssl._create_unverified_context = stale_unverified_context
            fake_urllib3_ssl.SSLContext = FakeTruststoreSSLContext
            fake_requests_adapters._preloaded_ssl_context = FakeTruststoreSSLContext(
                ssl.PROTOCOL_TLS_CLIENT
            )
            raise RuntimeError("boom halfway through injection")

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(side_effect=partially_mutating_inject),
            extract_from_ssl=mock.Mock(
                side_effect=RuntimeError("extract failed too")
            ),
        )
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_certifi = mock.Mock()
        fake_certifi.where.return_value = "certifi.pem"

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.ssl,
                    "create_default_context",
                    original_create_default_context,
                ):
                    with mock.patch.object(
                        launch_backend.ssl,
                        "_create_default_https_context",
                        original_create_default_context,
                    ):
                        with mock.patch.object(
                            launch_backend.ssl, "SSLContext", orig_ssl_context
                        ):
                            with mock.patch.dict(
                                "sys.modules",
                                {
                                    "truststore": fake_truststore,
                                    "certifi": fake_certifi,
                                    "urllib3.util.ssl_": fake_urllib3_ssl,
                                    "requests.adapters": fake_requests_adapters,
                                },
                            ):
                                launch_backend.configure_windows_safe_default_ssl_context()
                                server_ctx = launch_backend.ssl.SSLContext(
                                    ssl.PROTOCOL_TLS_SERVER
                                )
                                client_ctx = launch_backend.ssl.SSLContext(
                                    ssl.PROTOCOL_TLS_CLIENT
                                )
                                patched_context = (
                                    launch_backend.ssl.create_default_context()
                                )
                                https_context = (
                                    launch_backend.ssl._create_default_https_context()
                                )
                                restored_stdlib_context = (
                                    launch_backend.ssl._create_stdlib_context
                                )
                                restored_unverified_context = (
                                    launch_backend.ssl._create_unverified_context
                                )

        fake_truststore.extract_from_ssl.assert_called_once_with()
        self.assertFalse(launch_backend._TRUSTSTORE_INJECTED)
        self.assertIs(launch_backend._ORIGINAL_SSL_CONTEXT, orig_ssl_context)
        self.assertIs(
            launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT,
            original_create_default_context,
        )
        self.assertIs(type(server_ctx), orig_ssl_context)
        self.assertIsInstance(client_ctx, orig_ssl_context)
        self.assertNotIsInstance(client_ctx, FakeTruststoreSSLContext)
        self.assertIs(fake_urllib3_ssl.SSLContext, pre_urllib3_ssl_context)
        self.assertIs(
            fake_requests_adapters._preloaded_ssl_context, pre_requests_context
        )
        self.assertIs(restored_stdlib_context, pre_stdlib_context)
        self.assertIs(restored_unverified_context, pre_unverified_context)
        self.assertIs(patched_context, sentinel_context)
        self.assertIs(https_context, sentinel_context)
        self.assertEqual(
            original_create_default_context.call_args_list,
            [
                mock.call(
                    ssl.Purpose.SERVER_AUTH,
                    cafile="certifi.pem",
                    capath=None,
                    cadata=None,
                ),
                mock.call(
                    ssl.Purpose.SERVER_AUTH,
                    cafile="certifi.pem",
                    capath=None,
                    cadata=None,
                ),
            ],
        )

    def test_windows_ssl_context_rolls_back_all_ssl_globals_without_fallback(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext
        orig_create_default_context = ssl.create_default_context
        orig_https_context = ssl._create_default_https_context
        orig_stdlib_context = ssl._create_stdlib_context
        orig_unverified_context = ssl._create_unverified_context

        class FakeTruststoreSSLContext:
            def load_default_certs(
                self, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
            ) -> None:
                return None

        def mutating_inject() -> None:
            launch_backend.ssl.SSLContext = FakeTruststoreSSLContext
            launch_backend.ssl.create_default_context = mock.Mock()
            launch_backend.ssl._create_default_https_context = mock.Mock()
            launch_backend.ssl._create_stdlib_context = mock.Mock()
            launch_backend.ssl._create_unverified_context = mock.Mock()
            raise RuntimeError("inject failed after mutating ssl globals")

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(side_effect=mutating_inject),
            extract_from_ssl=mock.Mock(
                side_effect=RuntimeError("extract failed too")
            ),
        )

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.dict(
                    "sys.modules",
                    {"truststore": fake_truststore, "certifi": None},
                ):
                    launch_backend.configure_windows_safe_default_ssl_context()
                    self.assertIs(launch_backend.ssl.SSLContext, orig_ssl_context)
                    self.assertIs(
                        launch_backend.ssl.create_default_context,
                        orig_create_default_context,
                    )
                    self.assertIs(
                        launch_backend.ssl._create_default_https_context,
                        orig_https_context,
                    )
                    self.assertIs(
                        launch_backend.ssl._create_stdlib_context,
                        orig_stdlib_context,
                    )
                    self.assertIs(
                        launch_backend.ssl._create_unverified_context,
                        orig_unverified_context,
                    )

        fake_truststore.extract_from_ssl.assert_called_once_with()
        self.assertFalse(launch_backend._TRUSTSTORE_INJECTED)
        self.assertIsNone(launch_backend._ORIGINAL_SSL_CONTEXT)
        self.assertIsNone(launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT)

    def test_windows_ssl_context_rolls_back_consumers_imported_during_failed_injection(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext

        class FakeTruststoreSSLContext:
            def __init__(self, protocol: object = None) -> None:
                self.protocol = protocol

            def load_default_certs(
                self, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
            ) -> None:
                return None

            def load_verify_locations(
                self,
                cafile: object = None,
                capath: object = None,
                cadata: object = None,
            ) -> None:
                return None

            def wrap_socket(self, *args: object, **kwargs: object) -> object:
                return None

            def wrap_bio(self, *args: object, **kwargs: object) -> object:
                return None

            def get_ca_certs(self, binary_form: bool = False) -> list[object]:
                return []

            def cert_store_stats(self) -> dict[str, int]:
                return {}

        orig_ts_attrs = {
            attr: getattr(FakeTruststoreSSLContext, attr)
            for attr in launch_backend._TRUSTSTORE_PATCHED_ATTRS
        }

        def orig_late_wrap_socket(
            sock: object, *, ca_certs: object = None, ssl_context: object = None
        ) -> object:
            return None

        def orig_late_match_hostname(
            sock: object, *, ca_certs: object = None, ssl_context: object = None
        ) -> object:
            return None

        late_urllib3_ssl = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            ssl_wrap_socket=orig_late_wrap_socket,
        )
        late_urllib3_conn = types.SimpleNamespace(
            _ssl_wrap_socket_and_match_hostname=orig_late_match_hostname,
            ssl_wrap_socket=orig_late_wrap_socket,
        )
        class FakeLateHTTPAdapter:
            def cert_verify(
                self, conn: object, url: str, verify: object, cert: object
            ) -> None:
                return None

        orig_late_cert_verify = FakeLateHTTPAdapter.cert_verify
        late_requests_adapters = types.SimpleNamespace(
            _preloaded_ssl_context=FakeTruststoreSSLContext(ssl.PROTOCOL_TLS_CLIENT),
            HTTPAdapter=FakeLateHTTPAdapter,
        )

        def inject_that_loads_consumers() -> None:
            launch_backend.ssl.SSLContext = FakeTruststoreSSLContext
            launch_backend.sys.modules["urllib3.util.ssl_"] = late_urllib3_ssl
            launch_backend.sys.modules["urllib3.connection"] = late_urllib3_conn
            launch_backend.sys.modules["requests.adapters"] = late_requests_adapters

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(side_effect=inject_that_loads_consumers),
        )
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_certifi = mock.Mock()
        fake_certifi.where.return_value = "certifi.pem"
        real_patch_requests = launch_backend._patch_requests_default_verify_wrapper

        def failing_patch_requests() -> None:
            real_patch_requests()
            raise RuntimeError("requests cert_verify install failed")

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.ssl,
                    "create_default_context",
                    original_create_default_context,
                ):
                    with mock.patch.object(
                        launch_backend.ssl, "SSLContext", orig_ssl_context
                    ):
                        with mock.patch.object(
                            launch_backend,
                            "_patch_requests_default_verify_wrapper",
                            side_effect=failing_patch_requests,
                        ):
                            with mock.patch.dict(
                                "sys.modules",
                                {"truststore": fake_truststore, "certifi": fake_certifi},
                            ):
                                launch_backend.sys.modules.pop("urllib3.util.ssl_", None)
                                launch_backend.sys.modules.pop("urllib3.connection", None)
                                launch_backend.sys.modules.pop("requests.adapters", None)
                                launch_backend.configure_windows_safe_default_ssl_context()
                                fallback_ssl_context = launch_backend.ssl.SSLContext
                                server_ctx = fallback_ssl_context(
                                    ssl.PROTOCOL_TLS_SERVER
                                )
                                urllib3_client_ctx = late_urllib3_ssl.SSLContext(
                                    ssl.PROTOCOL_TLS_CLIENT
                                )
                                patched_context = (
                                    launch_backend.ssl.create_default_context()
                                )

        self.assertFalse(launch_backend._TRUSTSTORE_INJECTED)
        self.assertIs(launch_backend._ORIGINAL_SSL_CONTEXT, orig_ssl_context)
        self.assertIsNone(launch_backend._ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS)
        self.assertIs(type(server_ctx), orig_ssl_context)
        self.assertIs(late_urllib3_ssl.SSLContext, fallback_ssl_context)
        self.assertIs(late_urllib3_ssl.ssl_wrap_socket, orig_late_wrap_socket)
        self.assertIs(
            late_urllib3_conn._ssl_wrap_socket_and_match_hostname,
            orig_late_match_hostname,
        )
        self.assertIs(late_urllib3_conn.ssl_wrap_socket, orig_late_wrap_socket)
        self.assertIs(FakeLateHTTPAdapter.cert_verify, orig_late_cert_verify)
        self.assertIsInstance(urllib3_client_ctx, orig_ssl_context)
        self.assertNotIsInstance(urllib3_client_ctx, FakeTruststoreSSLContext)
        self.assertIsNone(late_requests_adapters._preloaded_ssl_context)
        for attr, orig_val in orig_ts_attrs.items():
            self.assertIs(getattr(FakeTruststoreSSLContext, attr), orig_val)
        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile="certifi.pem",
            capath=None,
            cadata=None,
        )

    def test_windows_ssl_context_certifi_fallback_respects_ssl_cert_env(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "custom-bundle.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")
            ca_dir = Path(temp_dir) / "certs"
            ca_dir.mkdir()

            for env_key, env_val, expected_cafile, expected_capath in (
                ("SSL_CERT_FILE", str(ca_file), str(ca_file), None),
                ("SSL_CERT_DIR", str(ca_dir), None, str(ca_dir)),
            ):
                with self.subTest(env_key=env_key):
                    launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
                    launch_backend._TRUSTSTORE_INJECTED = False
                    sentinel_context = mock.Mock(spec=ssl.SSLContext)
                    original_create_default_context = mock.Mock(
                        return_value=sentinel_context
                    )
                    fake_certifi = mock.Mock()
                    env_patch = {
                        "SSL_CERT_FILE": "",
                        "SSL_CERT_DIR": "",
                        env_key: env_val,
                    }

                    with mock.patch.object(launch_backend.sys, "platform", "win32"):
                        with mock.patch.dict(
                            launch_backend.os.environ, env_patch, clear=False
                        ):
                            with mock.patch.object(
                                launch_backend.ssl,
                                "create_default_context",
                                original_create_default_context,
                            ):
                                with mock.patch.dict(
                                    "sys.modules",
                                    {"truststore": None, "certifi": fake_certifi},
                                ):
                                    launch_backend.configure_windows_safe_default_ssl_context()
                                    patched_context = (
                                        launch_backend.ssl.create_default_context()
                                    )

                    self.assertIs(patched_context, sentinel_context)
                    original_create_default_context.assert_called_once_with(
                        ssl.Purpose.SERVER_AUTH,
                        cafile=expected_cafile,
                        capath=expected_capath,
                        cadata=None,
                    )
                    fake_certifi.where.assert_not_called()

    def test_windows_ssl_context_forwards_ssl_cert_env_without_certifi(self) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)

        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "corp-ca.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")

            with mock.patch.object(launch_backend.sys, "platform", "win32"):
                with mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": str(ca_file), "SSL_CERT_DIR": ""},
                    clear=False,
                ):
                    with mock.patch.object(
                        launch_backend.ssl,
                        "create_default_context",
                        original_create_default_context,
                    ):
                        with mock.patch.dict(
                            "sys.modules", {"truststore": None, "certifi": None}
                        ):
                            launch_backend.configure_windows_safe_default_ssl_context()
                            patched_context = (
                                launch_backend.ssl.create_default_context()
                            )

        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile=str(ca_file),
            capath=None,
            cadata=None,
        )

    def test_windows_ssl_context_respects_ssl_cert_env_in_isolated_mode(self) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_truststore = mock.Mock()
        fake_certifi = mock.Mock()
        fake_certifi.where.return_value = "certifi.pem"
        isolated_flags = types.SimpleNamespace(ignore_environment=1, isolated=1)

        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "isolated-ca.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")

            with mock.patch.object(launch_backend.sys, "platform", "win32"):
                with mock.patch.object(launch_backend.sys, "flags", isolated_flags):
                    with mock.patch.dict(
                        launch_backend.os.environ,
                        {"SSL_CERT_FILE": str(ca_file), "SSL_CERT_DIR": ""},
                        clear=False,
                    ):
                        with mock.patch.object(
                            launch_backend.ssl,
                            "create_default_context",
                            original_create_default_context,
                        ):
                            with mock.patch.dict(
                                "sys.modules",
                                {
                                    "truststore": fake_truststore,
                                    "certifi": fake_certifi,
                                },
                            ):
                                launch_backend.configure_windows_safe_default_ssl_context()
                                patched_context = (
                                    launch_backend.ssl.create_default_context()
                                )

        fake_truststore.inject_into_ssl.assert_not_called()
        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile=str(ca_file),
            capath=None,
            cadata=None,
        )
        fake_certifi.where.assert_not_called()

    def _assert_real_factory_explicit_ca_isolation(
        self,
        *,
        orig_ssl_context: type[ssl.SSLContext],
        expected_truststore_cls: type,
        sys_modules_patch: dict[str, object] | None = None,
    ) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "test-ca.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")

            modules_ctx = (
                mock.patch.dict("sys.modules", sys_modules_patch)
                if sys_modules_patch is not None
                else contextlib.nullcontext()
            )
            with (
                mock.patch.object(launch_backend.sys, "platform", "win32"),
                mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                    clear=False,
                ),
                modules_ctx,
                mock.patch.object(
                    orig_ssl_context,
                    "load_default_certs",
                    autospec=True,
                    return_value=None,
                ) as load_default_spy,
            ):
                launch_backend.configure_windows_safe_default_ssl_context()

                default_ctx = ssl.create_default_context()
                default_https = http.client.HTTPSConnection("localhost")
                explicit_file_ctx = ssl.create_default_context(cafile=str(ca_file))
                explicit_dir_ctx = ssl.create_default_context(capath=temp_dir)
                explicit_data_ctx = ssl.create_default_context(cadata=TEST_CA_PEM)
                server_ctx = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH)

                with mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": str(ca_file), "SSL_CERT_DIR": ""},
                    clear=False,
                ):
                    post_env_file_ctx = ssl.create_default_context()
                    post_env_https = http.client.HTTPSConnection("localhost")
                    post_env_direct_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                    post_env_direct_ctx.load_default_certs()

                with mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": temp_dir},
                    clear=False,
                ):
                    post_env_dir_ctx = ssl.create_default_context()

        self.assertTrue(launch_backend._TRUSTSTORE_INJECTED)
        self.assertIs(type(default_ctx), expected_truststore_cls)
        self.assertIs(type(default_https._context), expected_truststore_cls)

        for ctx in (
            explicit_file_ctx,
            explicit_dir_ctx,
            explicit_data_ctx,
            post_env_file_ctx,
            post_env_https._context,
            post_env_dir_ctx,
            server_ctx,
        ):
            self.assertIs(type(ctx), orig_ssl_context)
            self.assertNotIsInstance(ctx, expected_truststore_cls)

        self.assertIsInstance(post_env_direct_ctx, orig_ssl_context)
        self.assertNotIsInstance(post_env_direct_ctx, expected_truststore_cls)
        for ctx in (
            explicit_file_ctx,
            explicit_data_ctx,
            post_env_file_ctx,
            post_env_https._context,
            post_env_direct_ctx,
        ):
            self.assertEqual(ctx.cert_store_stats()["x509_ca"], 1)

        load_default_spy.assert_not_called()

    def test_windows_ssl_context_real_factory_preserves_explicit_ca_and_post_injection_env(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext
        orig_ts_load = mock.Mock()

        class FakeTruststoreSSLContext(orig_ssl_context):
            def __init__(self, protocol: object = ssl.PROTOCOL_TLS_CLIENT) -> None:
                self._protocol = protocol

            load_default_certs = orig_ts_load

        def fake_inject_into_ssl() -> None:
            launch_backend.ssl.SSLContext = FakeTruststoreSSLContext

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(side_effect=fake_inject_into_ssl),
        )

        self._assert_real_factory_explicit_ca_isolation(
            orig_ssl_context=orig_ssl_context,
            expected_truststore_cls=FakeTruststoreSSLContext,
            sys_modules_patch={"truststore": fake_truststore, "certifi": None},
        )
        orig_ts_load.assert_not_called()

    @unittest.skipUnless(_HAS_REAL_TRUSTSTORE, "truststore not installed")
    def test_windows_ssl_context_real_truststore_preserves_explicit_ca_and_post_injection_env(
        self,
    ) -> None:
        import truststore

        orig_ssl_context = ssl.SSLContext
        saved_ts_attrs = {
            attr: getattr(truststore.SSLContext, attr)
            for attr in launch_backend._TRUSTSTORE_PATCHED_ATTRS
        }

        def cleanup_real_truststore() -> None:
            truststore.extract_from_ssl()
            for attr, value in saved_ts_attrs.items():
                setattr(truststore.SSLContext, attr, value)

        self.addCleanup(cleanup_real_truststore)

        self._assert_real_factory_explicit_ca_isolation(
            orig_ssl_context=orig_ssl_context,
            expected_truststore_cls=truststore.SSLContext,
        )

    def test_windows_ssl_context_urllib3_explicit_ca_wrapper_and_load_verify_locations_guard(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext
        truststore_wrap_socket_calls: list[object] = []
        truststore_wrap_bio_calls: list[object] = []
        stdlib_wrap_socket_calls: list[object] = []
        stdlib_wrap_bio_calls: list[object] = []

        class FakeInnerStdlibContext:
            def __init__(self, protocol: object = ssl.PROTOCOL_TLS_CLIENT) -> None:
                self.protocol = protocol
                self.sslsocket_class = object()
                self.sslobject_class = object()
                self.loaded_verify: list[tuple[object, object, object]] = []

            def load_verify_locations(
                self,
                cafile: object = None,
                capath: object = None,
                cadata: object = None,
            ) -> None:
                self.loaded_verify.append((cafile, capath, cadata))

            def wrap_socket(self, sock: object, **kwargs: object) -> object:
                stdlib_wrap_socket_calls.append((self, sock, kwargs))
                return ("stdlib-sock", self)

            def wrap_bio(
                self, incoming: object, outgoing: object, **kwargs: object
            ) -> object:
                stdlib_wrap_bio_calls.append((self, incoming, outgoing, kwargs))
                return ("stdlib-bio", self)

            def get_ca_certs(self, binary_form: bool = False) -> list[object]:
                return [{"binary_form": binary_form, "loaded": len(self.loaded_verify)}]

            def cert_store_stats(self) -> dict[str, int]:
                return {"x509_ca": len(self.loaded_verify)}

        class FakeTruststoreSSLContext(orig_ssl_context):
            def __init__(self, protocol: object = ssl.PROTOCOL_TLS_CLIENT) -> None:
                self._ctx = FakeInnerStdlibContext(protocol)
                self._ctx_lock = launch_backend.threading.RLock()

            def load_default_certs(
                self, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
            ) -> None:
                return None

            def load_verify_locations(
                self,
                cafile: object = None,
                capath: object = None,
                cadata: object = None,
            ) -> None:
                self._ctx.load_verify_locations(
                    cafile=cafile, capath=capath, cadata=cadata
                )

            def wrap_socket(self, sock: object, **kwargs: object) -> object:
                truststore_wrap_socket_calls.append((self, sock, kwargs))
                return ("truststore-sock", self)

            def wrap_bio(
                self, incoming: object, outgoing: object, **kwargs: object
            ) -> object:
                truststore_wrap_bio_calls.append((self, incoming, outgoing, kwargs))
                return ("truststore-bio", self)

            def get_ca_certs(self, binary_form: bool = False) -> list[object]:
                raise NotImplementedError()

            def cert_store_stats(self) -> dict[str, int]:
                raise NotImplementedError()

        captured_contexts: list[tuple[str, object]] = []
        fake_urllib3_ssl = types.SimpleNamespace(SSLContext=orig_ssl_context)

        def fake_ssl_wrap_socket(
            sock: object,
            keyfile: object = None,
            certfile: object = None,
            cert_reqs: object = None,
            ca_certs: object = None,
            server_hostname: object = None,
            ssl_version: object = None,
            ciphers: object = None,
            ssl_context: object = None,
            ca_cert_dir: object = None,
            key_password: object = None,
            ca_cert_data: object = None,
            tls_in_tls: bool = False,
        ) -> object:
            ctx = ssl_context or fake_urllib3_ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            if ca_certs or ca_cert_dir or ca_cert_data:
                ctx.load_verify_locations(ca_certs, ca_cert_dir, ca_cert_data)
            captured_contexts.append(("ssl_wrap_socket", ctx))
            return ctx

        fake_urllib3_ssl.ssl_wrap_socket = fake_ssl_wrap_socket

        def fake_ssl_wrap_and_match(
            sock: object,
            *,
            ca_certs: object = None,
            ca_cert_dir: object = None,
            ca_cert_data: object = None,
            ssl_context: object = None,
        ) -> object:
            ctx = ssl_context or fake_urllib3_ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            if ca_certs or ca_cert_dir or ca_cert_data:
                ctx.load_verify_locations(ca_certs, ca_cert_dir, ca_cert_data)
            captured_contexts.append(("match_hostname", ctx))
            return ctx

        fake_urllib3_conn = types.SimpleNamespace(
            _ssl_wrap_socket_and_match_hostname=fake_ssl_wrap_and_match,
            ssl_wrap_socket=fake_ssl_wrap_socket,
        )

        class FakeHTTPAdapter:
            def cert_verify(
                self, conn: object, url: str, verify: object, cert: object
            ) -> None:
                if url.lower().startswith("https") and verify:
                    conn.cert_reqs = "CERT_REQUIRED"  # type: ignore[attr-defined]
                    conn.ca_certs = (  # type: ignore[attr-defined]
                        "default-certifi.pem" if verify is True else verify
                    )
                    conn.ca_cert_dir = None  # type: ignore[attr-defined]
                else:
                    conn.cert_reqs = "CERT_NONE"  # type: ignore[attr-defined]
                    conn.ca_certs = None  # type: ignore[attr-defined]
                    conn.ca_cert_dir = None  # type: ignore[attr-defined]
                if cert:
                    cert_file = cert[0] if isinstance(cert, tuple) else cert
                    key_file = cert[1] if isinstance(cert, tuple) else None
                    if cert_file == "/nonexistent/client.pem":
                        raise OSError(f"missing cert: {cert_file}")
                    conn.cert_file = cert_file  # type: ignore[attr-defined]
                    conn.key_file = key_file  # type: ignore[attr-defined]

        class SpyConn:
            def __init__(self, initial_cert_reqs: object = "CERT_REQUIRED") -> None:
                self._cert_reqs = initial_cert_reqs
                self.cert_reqs_history: list[object] = []
                self.ca_certs: object = "stale-ca.pem"
                self.ca_cert_dir: object = "/stale/dir"
                self.cert_file: object = None
                self.key_file: object = None

            @property
            def cert_reqs(self) -> object:
                return self._cert_reqs

            @cert_reqs.setter
            def cert_reqs(self, value: object) -> None:
                self.cert_reqs_history.append(value)
                self._cert_reqs = value

        fake_requests_adapters = types.SimpleNamespace(HTTPAdapter=FakeHTTPAdapter)

        def fake_inject_into_ssl() -> None:
            launch_backend.ssl.SSLContext = FakeTruststoreSSLContext
            fake_urllib3_ssl.SSLContext = FakeTruststoreSSLContext

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(side_effect=fake_inject_into_ssl),
        )

        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "test-ca.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")

            with (
                mock.patch.object(launch_backend.sys, "platform", "win32"),
                mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                    clear=False,
                ),
                mock.patch.dict(
                    "sys.modules",
                    {
                        "truststore": fake_truststore,
                        "certifi": None,
                        "urllib3": types.SimpleNamespace(),
                        "urllib3.util.ssl_": fake_urllib3_ssl,
                        "urllib3.connection": fake_urllib3_conn,
                        "requests": types.SimpleNamespace(),
                        "requests.adapters": fake_requests_adapters,
                    },
                ),
            ):
                launch_backend.configure_windows_safe_default_ssl_context()

                # 1. Default urllib3 connection (no explicit CA) keeps truststore.
                default_ctx = fake_urllib3_conn._ssl_wrap_socket_and_match_hostname(
                    object()
                )
                # 2. Explicit ca_certs / ca_cert_dir / ca_cert_data stay on original stdlib SSLContext.
                ca_file_ctx = fake_urllib3_conn._ssl_wrap_socket_and_match_hostname(
                    object(), ca_certs=str(ca_file)
                )
                ca_dir_ctx = fake_urllib3_conn._ssl_wrap_socket_and_match_hostname(
                    object(), ca_cert_dir=temp_dir
                )
                ca_data_ctx = fake_urllib3_conn._ssl_wrap_socket_and_match_hostname(
                    object(), ca_cert_data=TEST_CA_PEM
                )
                # 3. Direct urllib3.util.ssl_.ssl_wrap_socket positional and keyword calls.
                pos_ca_ctx = fake_urllib3_ssl.ssl_wrap_socket(
                    object(), None, None, None, str(ca_file)
                )
                default_wrap_ctx = fake_urllib3_ssl.ssl_wrap_socket(object())

                # 4. Requests HTTPAdapter.cert_verify keeps verify=True (including mTLS
                #    client cert) on truststore (no DEFAULT_CA_BUNDLE_PATH), never writes
                #    CERT_NONE to the live shared conn (even with valid or missing cert),
                #    and still populates conn.ca_certs for explicit string verify=<path>.
                adapter = FakeHTTPAdapter()
                conn_default_no_cert = SpyConn()
                adapter.cert_verify(
                    conn_default_no_cert,
                    "https://example.test/",
                    True,
                    None,
                )
                conn_default = SpyConn()
                adapter.cert_verify(
                    conn_default,
                    "https://example.test/",
                    True,
                    ("client.pem", "client.key"),
                )
                conn_missing_cert = SpyConn()
                with self.assertRaises(OSError):
                    adapter.cert_verify(
                        conn_missing_cert,
                        "https://example.test/",
                        True,
                        "/nonexistent/client.pem",
                    )
                conn_explicit = SpyConn()
                adapter.cert_verify(
                    conn_explicit,
                    "https://example.test/",
                    "default-certifi.pem",
                    None,
                )
                conn_unverified = SpyConn()
                adapter.cert_verify(
                    conn_unverified, "https://example.test/", False, None
                )

                # 5. Direct SSLContext(PROTOCOL_TLS_CLIENT) + load_verify_locations()
                #    switches wrap_socket()/wrap_bio() back to its underlying stdlib _ctx.
                direct_default_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                default_sock_result = direct_default_ctx.wrap_socket(
                    "sock-default", server_hostname="example.test"
                )
                default_bio_result = direct_default_ctx.wrap_bio(
                    "in-default", "out-default", server_hostname="example.test"
                )

                direct_custom_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                with self.assertRaises(NotImplementedError):
                    direct_custom_ctx.cert_store_stats()
                with self.assertRaises(NotImplementedError):
                    direct_custom_ctx.get_ca_certs()
                direct_custom_ctx.load_verify_locations(cafile=str(ca_file))
                custom_ca_certs = direct_custom_ctx.get_ca_certs(binary_form=True)
                custom_store_stats = direct_custom_ctx.cert_store_stats()
                custom_sock_result = direct_custom_ctx.wrap_socket(
                    "sock-custom", server_hostname="example.test"
                )
                custom_bio_result = direct_custom_ctx.wrap_bio(
                    "in-custom", "out-custom", server_hostname="example.test"
                )

        self.assertIs(type(default_ctx), FakeTruststoreSSLContext)
        self.assertIs(type(default_wrap_ctx), FakeTruststoreSSLContext)
        self.assertEqual(conn_default_no_cert.cert_reqs, "CERT_REQUIRED")
        self.assertNotIn("CERT_NONE", conn_default_no_cert.cert_reqs_history)
        self.assertIsNone(conn_default_no_cert.ca_certs)
        self.assertIsNone(conn_default_no_cert.ca_cert_dir)
        self.assertEqual(conn_default.cert_reqs, "CERT_REQUIRED")
        self.assertNotIn("CERT_NONE", conn_default.cert_reqs_history)
        self.assertIsNone(conn_default.ca_certs)
        self.assertIsNone(conn_default.ca_cert_dir)
        self.assertEqual(conn_default.cert_file, "client.pem")
        self.assertEqual(conn_default.key_file, "client.key")
        self.assertEqual(conn_missing_cert.cert_reqs, "CERT_REQUIRED")
        self.assertNotIn("CERT_NONE", conn_missing_cert.cert_reqs_history)
        self.assertEqual(conn_explicit.cert_reqs, "CERT_REQUIRED")
        self.assertEqual(conn_explicit.ca_certs, "default-certifi.pem")
        self.assertEqual(conn_unverified.cert_reqs, "CERT_NONE")
        self.assertIsNone(conn_unverified.ca_certs)
        for explicit_ctx in (ca_file_ctx, ca_dir_ctx, ca_data_ctx, pos_ca_ctx):
            self.assertIs(type(explicit_ctx), orig_ssl_context)
            self.assertNotIsInstance(explicit_ctx, FakeTruststoreSSLContext)
        for loaded_ctx in (ca_file_ctx, ca_data_ctx, pos_ca_ctx):
            self.assertEqual(loaded_ctx.cert_store_stats()["x509_ca"], 1)

        self.assertEqual(default_sock_result[0], "truststore-sock")
        self.assertEqual(default_bio_result[0], "truststore-bio")
        self.assertEqual(custom_sock_result[0], "stdlib-sock")
        self.assertEqual(custom_bio_result[0], "stdlib-bio")
        self.assertEqual(custom_ca_certs, [{"binary_form": True, "loaded": 1}])
        self.assertEqual(custom_store_stats, {"x509_ca": 1})
        self.assertIs(direct_custom_ctx._ctx.sslsocket_class, ssl.SSLSocket)
        self.assertIs(direct_custom_ctx._ctx.sslobject_class, ssl.SSLObject)
        self.assertEqual(len(truststore_wrap_socket_calls), 1)
        self.assertEqual(len(truststore_wrap_bio_calls), 1)
        self.assertEqual(len(stdlib_wrap_socket_calls), 1)
        self.assertEqual(len(stdlib_wrap_bio_calls), 1)

    def test_windows_ssl_context_requests_232_preloaded_context_not_poisoned_by_transient_env(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext
        preloaded_load_verify_calls: list[tuple[object, object, object]] = []

        class FakeInnerStdlibContext:
            def __init__(self, protocol: object = ssl.PROTOCOL_TLS_CLIENT) -> None:
                self.protocol = protocol
                self.sslsocket_class = object()
                self.sslobject_class = object()

            def load_verify_locations(
                self,
                cafile: object = None,
                capath: object = None,
                cadata: object = None,
            ) -> None:
                preloaded_load_verify_calls.append((cafile, capath, cadata))

            def wrap_socket(self, sock: object, **kwargs: object) -> object:
                return ("stdlib-sock", self)

            def wrap_bio(
                self, incoming: object, outgoing: object, **kwargs: object
            ) -> object:
                return ("stdlib-bio", self)

        class FakeTruststoreSSLContext(orig_ssl_context):
            def __init__(self, protocol: object = ssl.PROTOCOL_TLS_CLIENT) -> None:
                self._ctx = FakeInnerStdlibContext(protocol)
                self._ctx_lock = launch_backend.threading.RLock()

            def load_default_certs(
                self, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
            ) -> None:
                return None

            def load_verify_locations(
                self,
                cafile: object = None,
                capath: object = None,
                cadata: object = None,
            ) -> None:
                self._ctx.load_verify_locations(
                    cafile=cafile, capath=capath, cadata=cadata
                )

            def wrap_socket(self, sock: object, **kwargs: object) -> object:
                return ("truststore-sock", self)

            def wrap_bio(
                self, incoming: object, outgoing: object, **kwargs: object
            ) -> object:
                return ("truststore-bio", self)

        fake_urllib3_ssl = types.SimpleNamespace(SSLContext=orig_ssl_context)

        def fake_ssl_wrap_and_match(
            sock: object,
            *,
            ca_certs: object = None,
            ca_cert_dir: object = None,
            ca_cert_data: object = None,
            ssl_context: object = None,
        ) -> object:
            ctx = ssl_context or fake_urllib3_ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
            if ca_certs or ca_cert_dir or ca_cert_data:
                ctx.load_verify_locations(ca_certs, ca_cert_dir, ca_cert_data)
            return ctx

        fake_urllib3_ssl.ssl_wrap_socket = fake_ssl_wrap_and_match
        fake_urllib3_conn = types.SimpleNamespace(
            _ssl_wrap_socket_and_match_hostname=fake_ssl_wrap_and_match,
            ssl_wrap_socket=fake_ssl_wrap_and_match,
        )

        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "default-certifi.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")

            class FakeRequests232Adapter:
                def cert_verify(
                    self, conn: object, url: str, verify: object, cert: object
                ) -> None:
                    if url.lower().startswith("https") and verify:
                        conn.cert_reqs = "CERT_REQUIRED"  # type: ignore[attr-defined]
                        conn.ca_certs = str(ca_file) if verify is True else verify  # type: ignore[attr-defined]
                        conn.ca_cert_dir = None  # type: ignore[attr-defined]
                    else:
                        conn.cert_reqs = "CERT_NONE"  # type: ignore[attr-defined]
                        conn.ca_certs = None  # type: ignore[attr-defined]
                        conn.ca_cert_dir = None  # type: ignore[attr-defined]

            fake_requests_adapters = types.SimpleNamespace(
                HTTPAdapter=FakeRequests232Adapter,
                _preloaded_ssl_context=None,
            )

            def fake_inject_into_ssl() -> None:
                launch_backend.ssl.SSLContext = FakeTruststoreSSLContext
                fake_urllib3_ssl.SSLContext = FakeTruststoreSSLContext
                fake_requests_adapters._preloaded_ssl_context = (
                    FakeTruststoreSSLContext(ssl.PROTOCOL_TLS_CLIENT)
                )

            fake_truststore = types.SimpleNamespace(
                SSLContext=FakeTruststoreSSLContext,
                inject_into_ssl=mock.Mock(side_effect=fake_inject_into_ssl),
            )

            with (
                mock.patch.object(launch_backend.sys, "platform", "win32"),
                mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                    clear=False,
                ),
                mock.patch.dict(
                    "sys.modules",
                    {
                        "truststore": fake_truststore,
                        "certifi": None,
                        "urllib3": types.SimpleNamespace(),
                        "urllib3.util.ssl_": fake_urllib3_ssl,
                        "urllib3.connection": fake_urllib3_conn,
                        "requests": types.SimpleNamespace(),
                        "requests.adapters": fake_requests_adapters,
                    },
                ),
            ):
                launch_backend.configure_windows_safe_default_ssl_context()
                preloaded = fake_requests_adapters._preloaded_ssl_context
                orig_sslsocket_cls = preloaded._ctx.sslsocket_class
                adapter = FakeRequests232Adapter()

                # 1. Transient post-injection SSL_CERT_FILE causes Requests 2.32 to pass
                #    both _preloaded_ssl_context and conn.ca_certs = DEFAULT_CA_BUNDLE_PATH.
                with mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": str(ca_file)},
                    clear=False,
                ):
                    conn_during_env = types.SimpleNamespace()
                    adapter.cert_verify(
                        conn_during_env, "https://example.test/", True, None
                    )
                    ctx_during_env = (
                        fake_urllib3_conn._ssl_wrap_socket_and_match_hostname(
                            object(),
                            ca_certs=conn_during_env.ca_certs,
                            ssl_context=preloaded,
                        )
                    )

                # 2. Once SSL_CERT_FILE is cleared, future verify=True requests must keep
                #    using the unpoisoned _preloaded_ssl_context (truststore).
                conn_after_env = types.SimpleNamespace()
                adapter.cert_verify(conn_after_env, "https://example.test/", True, None)
                ctx_after_env = fake_urllib3_conn._ssl_wrap_socket_and_match_hostname(
                    object(),
                    ca_certs=conn_after_env.ca_certs,
                    ssl_context=preloaded,
                )
                wrap_after = ctx_after_env.wrap_socket(
                    "sock-after", server_hostname="example.test"
                )

        self.assertIs(type(ctx_during_env), orig_ssl_context)
        self.assertNotIsInstance(ctx_during_env, FakeTruststoreSSLContext)
        self.assertEqual(ctx_during_env.cert_store_stats()["x509_ca"], 1)
        self.assertEqual(preloaded_load_verify_calls, [])
        self.assertFalse(getattr(preloaded, "_astrbot_use_stdlib_verify", False))
        self.assertIs(preloaded._ctx.sslsocket_class, orig_sslsocket_cls)
        self.assertIs(ctx_after_env, preloaded)
        self.assertEqual(wrap_after[0], "truststore-sock")

    def test_windows_ssl_context_urllib3_patch_does_not_import_connection_when_urllib3_absent(
        self,
    ) -> None:
        fake_urllib3_ssl = types.SimpleNamespace(
            SSLContext=ssl.SSLContext,
            ssl_wrap_socket=lambda sock, *, ca_certs=None, ssl_context=None: None,
        )
        real_import = builtins.__import__
        imported_names: list[str] = []

        def spy_import(
            name: str,
            globals_dict: object = None,
            locals_dict: object = None,
            fromlist: tuple[str, ...] = (),
            level: int = 0,
        ) -> object:
            imported_names.append(name)
            return real_import(name, globals_dict, locals_dict, fromlist, level)

        with mock.patch.dict(
            "sys.modules", {"urllib3.util.ssl_": fake_urllib3_ssl}, clear=False
        ):
            launch_backend.sys.modules.pop("urllib3", None)
            launch_backend.sys.modules.pop("urllib3.connection", None)
            with mock.patch.object(builtins, "__import__", side_effect=spy_import):
                launch_backend._patch_urllib3_explicit_ca_wrappers()

        self.assertNotIn("urllib3.connection", imported_names)
        self.assertTrue(
            getattr(
                fake_urllib3_ssl.ssl_wrap_socket,
                "_astrbot_windows_explicit_ca_guard",
                False,
            )
        )

    def test_windows_ssl_context_warns_when_expected_hook_attributes_or_internals_are_missing(
        self,
    ) -> None:
        class BareTruststoreSSLContext:
            def __init__(self, protocol: object = None) -> None:
                self.protocol = protocol
                self.verify_mode = ssl.CERT_NONE
                self.check_hostname = False

        class RestructuredTruststoreSSLContext:
            def __init__(self, protocol: object = None) -> None:
                self.protocol = protocol

            def load_default_certs(
                self, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
            ) -> None:
                return None

            def load_verify_locations(
                self,
                cafile: object = None,
                capath: object = None,
                cadata: object = None,
            ) -> None:
                return None

            def wrap_socket(self, sock: object, **kwargs: object) -> object:
                return ("truststore-fallback-sock", sock)

            def wrap_bio(
                self, incoming: object, outgoing: object, **kwargs: object
            ) -> object:
                return ("truststore-fallback-bio", incoming, outgoing)

        # 1. Missing methods on truststore.SSLContext emit warnings and avoid
        #    delegating to unguarded _ORIGINAL_CREATE_DEFAULT_CONTEXT.
        fake_bare_truststore = types.SimpleNamespace(
            SSLContext=BareTruststoreSSLContext,
            inject_into_ssl=mock.Mock(
                side_effect=lambda: setattr(
                    launch_backend.ssl, "SSLContext", BareTruststoreSSLContext
                )
            ),
        )
        unguarded_create = mock.Mock(
            side_effect=AssertionError("must not delegate when load_default_certs is unguarded")
        )
        fake_empty_urllib3_ssl = types.SimpleNamespace()
        fake_empty_urllib3_conn = types.SimpleNamespace()
        fake_empty_requests_adapters = types.SimpleNamespace()
        stderr_buf = io.StringIO()

        with (
            mock.patch.object(launch_backend.sys, "platform", "win32"),
            mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ),
            mock.patch.object(
                launch_backend.ssl, "create_default_context", unguarded_create
            ),
            mock.patch.dict(
                "sys.modules",
                {
                    "truststore": fake_bare_truststore,
                    "certifi": None,
                    "urllib3.util.ssl_": fake_empty_urllib3_ssl,
                    "urllib3.connection": fake_empty_urllib3_conn,
                    "requests.adapters": fake_empty_requests_adapters,
                },
            ),
            contextlib.redirect_stderr(stderr_buf),
        ):
            launch_backend.configure_windows_safe_default_ssl_context()
            ctx = launch_backend.ssl.create_default_context()

        stderr_output = stderr_buf.getvalue()
        self.assertFalse(launch_backend._TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED)
        self.assertIs(type(ctx), BareTruststoreSSLContext)
        self.assertEqual(ctx.verify_mode, ssl.CERT_REQUIRED)
        self.assertTrue(ctx.check_hostname)
        unguarded_create.assert_not_called()
        for expected_snippet in (
            "truststore.SSLContext.load_default_certs is missing or not callable",
            "truststore.SSLContext.load_verify_locations is missing or not callable",
            "truststore.SSLContext.wrap_socket is missing or not callable",
            "truststore.SSLContext.wrap_bio is missing or not callable",
            "urllib3.util.ssl_.SSLContext is missing",
            "urllib3.util.ssl_.ssl_wrap_socket is missing or not callable",
            "urllib3.connection is missing expected hook attribute(s) (_ssl_wrap_socket_and_match_hostname, ssl_wrap_socket)",
            "requests.adapters.HTTPAdapter is missing",
        ):
            self.assertIn(expected_snippet, stderr_output)

        # 2. Missing private internals (_ctx / _ctx_lock) on a truststore.SSLContext
        #    instance and missing HTTPAdapter.cert_verify emit explicit warnings.
        stderr_buf_2 = io.StringIO()
        fake_restructured_ts = types.SimpleNamespace(
            SSLContext=RestructuredTruststoreSSLContext
        )
        fake_requests_no_cert_verify = types.SimpleNamespace(
            HTTPAdapter=type("BrokenHTTPAdapter", (), {})
        )
        with contextlib.redirect_stderr(stderr_buf_2):
            launch_backend._patch_truststore_ssl_context_methods(fake_restructured_ts)
            restructured_ctx = RestructuredTruststoreSSLContext(ssl.PROTOCOL_TLS_CLIENT)
            restructured_ctx.load_verify_locations(cafile="custom.pem")
            sock_res = restructured_ctx.wrap_socket("dummy-sock")
            bio_res = restructured_ctx.wrap_bio("in", "out")
            launch_backend._patch_requests_default_verify_wrapper(
                fake_requests_no_cert_verify
            )

        stderr_output_2 = stderr_buf_2.getvalue()
        self.assertEqual(sock_res[0], "truststore-fallback-sock")
        self.assertEqual(bio_res[0], "truststore-fallback-bio")
        for expected_snippet in (
            "truststore.SSLContext is missing expected internals (_ctx, _ctx_lock)",
            "truststore.SSLContext._ctx.wrap_socket is unavailable after load_verify_locations()",
            "truststore.SSLContext._ctx.wrap_bio is unavailable after load_verify_locations()",
            "requests.adapters.HTTPAdapter.cert_verify is missing or not callable",
        ):
            self.assertIn(expected_snippet, stderr_output_2)

    def test_windows_ssl_context_hooks_requests_and_urllib3_on_demand_when_not_eagerly_imported(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext

        class FakeTruststoreSSLContext(orig_ssl_context):
            def __init__(self, protocol: object = ssl.PROTOCOL_TLS_CLIENT) -> None:
                self._protocol = protocol

            def load_default_certs(
                self, purpose: ssl.Purpose = ssl.Purpose.SERVER_AUTH
            ) -> None:
                return None

        # Simulate a future truststore.inject_into_ssl() that does NOT eagerly
        # import requests.adapters or urllib3.
        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(
                side_effect=lambda: setattr(
                    launch_backend.ssl, "SSLContext", FakeTruststoreSSLContext
                )
            ),
        )

        with tempfile.TemporaryDirectory() as temp_dir:
            root = Path(temp_dir)
            (root / "requests").mkdir()
            (root / "requests" / "__init__.py").write_text("", encoding="utf-8")
            (root / "requests" / "adapters.py").write_text(
                "class HTTPAdapter:\n"
                "    def cert_verify(self, conn, url, verify, cert):\n"
                "        if url.lower().startswith('https') and verify:\n"
                "            conn.cert_reqs = 'CERT_REQUIRED'\n"
                "            conn.ca_certs = 'default-certifi.pem' if verify is True else verify\n"
                "            conn.ca_cert_dir = None\n"
                "        else:\n"
                "            conn.cert_reqs = 'CERT_NONE'\n"
                "            conn.ca_certs = None\n"
                "            conn.ca_cert_dir = None\n",
                encoding="utf-8",
            )
            (root / "urllib3" / "util").mkdir(parents=True)
            (root / "urllib3" / "__init__.py").write_text("", encoding="utf-8")
            (root / "urllib3" / "util" / "__init__.py").write_text("", encoding="utf-8")
            (root / "urllib3" / "util" / "ssl_.py").write_text(
                "import ssl\n"
                "from ssl import SSLContext\n"
                "def ssl_wrap_socket(sock, *, ca_certs=None, ca_cert_dir=None, ca_cert_data=None, ssl_context=None):\n"
                "    return ssl_context or SSLContext(ssl.PROTOCOL_TLS_CLIENT)\n",
                encoding="utf-8",
            )
            (root / "urllib3" / "connection.py").write_text(
                "import ssl\n"
                "from urllib3.util.ssl_ import SSLContext, ssl_wrap_socket\n"
                "def _ssl_wrap_socket_and_match_hostname(sock, *, ca_certs=None, ca_cert_dir=None, ca_cert_data=None, ssl_context=None):\n"
                "    return ssl_context or SSLContext(ssl.PROTOCOL_TLS_CLIENT)\n",
                encoding="utf-8",
            )

            modules_to_isolate = [
                name
                for name in list(sys.modules)
                if name == "requests"
                or name.startswith("requests.")
                or name == "urllib3"
                or name.startswith("urllib3.")
            ]
            with (
                mock.patch.object(launch_backend.sys, "platform", "win32"),
                mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                    clear=False,
                ),
                mock.patch.object(sys, "path", [str(root), *sys.path]),
                mock.patch.dict(
                    "sys.modules",
                    {"truststore": fake_truststore, "certifi": None},
                ),
            ):
                for mod_name in modules_to_isolate:
                    sys.modules.pop(mod_name, None)
                importlib.invalidate_caches()

                launch_backend.configure_windows_safe_default_ssl_context()
                self.assertNotIn("requests", sys.modules)
                self.assertNotIn("requests.adapters", sys.modules)
                self.assertNotIn("urllib3.util.ssl_", sys.modules)
                self.assertNotIn("urllib3.connection", sys.modules)
                self.assertIn(launch_backend._DEFERRED_SSL_IMPORT_HOOK, sys.meta_path)

                requests_adapters = importlib.import_module("requests.adapters")
                urllib3_ssl = importlib.import_module("urllib3.util.ssl_")
                urllib3_conn = importlib.import_module("urllib3.connection")

                self.assertNotIsInstance(
                    requests_adapters.__loader__, launch_backend._PostImportHookLoader
                )
                self.assertNotIsInstance(
                    requests_adapters.__spec__.loader,
                    launch_backend._PostImportHookLoader,
                )
                self.assertTrue(
                    getattr(
                        requests_adapters.HTTPAdapter.cert_verify,
                        "_astrbot_windows_truststore_verify",
                        False,
                    )
                )
                self.assertTrue(
                    getattr(
                        urllib3_ssl.ssl_wrap_socket,
                        "_astrbot_windows_explicit_ca_guard",
                        False,
                    )
                )
                self.assertTrue(
                    getattr(
                        urllib3_conn._ssl_wrap_socket_and_match_hostname,
                        "_astrbot_windows_explicit_ca_guard",
                        False,
                    )
                )

                conn_default = types.SimpleNamespace()
                requests_adapters.HTTPAdapter().cert_verify(
                    conn_default, "https://example.test/", True, None
                )
                self.assertEqual(conn_default.cert_reqs, "CERT_REQUIRED")
                self.assertIsNone(conn_default.ca_certs)

                default_urllib3_ctx = urllib3_conn._ssl_wrap_socket_and_match_hostname(
                    object()
                )
                explicit_urllib3_ctx = (
                    urllib3_conn._ssl_wrap_socket_and_match_hostname(
                        object(), ca_certs="custom.pem"
                    )
                )
                self.assertIs(type(default_urllib3_ctx), FakeTruststoreSSLContext)
                self.assertIs(type(explicit_urllib3_ctx), orig_ssl_context)

                # Rollback cleans up the deferred finder from sys.meta_path.
                finder = launch_backend._DEFERRED_SSL_IMPORT_HOOK
                launch_backend._remove_deferred_ssl_import_hook()
                self.assertNotIn(finder, sys.meta_path)
                self.assertIsNone(launch_backend._DEFERRED_SSL_IMPORT_HOOK)

        # When requests is absent (not installed), startup must succeed cleanly.
        launch_backend._ORIGINAL_SSL_CONTEXT = None
        launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
        launch_backend._ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
        launch_backend._TRUSTSTORE_INJECTED = False
        launch_backend._TRUSTSTORE_LOAD_DEFAULT_CERTS_GUARDED = False
        stderr_absent = io.StringIO()
        with (
            mock.patch.object(launch_backend.sys, "platform", "win32"),
            mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ),
            mock.patch.dict(
                "sys.modules",
                {
                    "truststore": fake_truststore,
                    "certifi": None,
                    "requests": None,
                    "requests.adapters": None,
                },
            ),
            contextlib.redirect_stderr(stderr_absent),
        ):
            launch_backend.configure_windows_safe_default_ssl_context()
            with self.assertRaises(ModuleNotFoundError):
                importlib.import_module("requests.adapters")
        self.assertTrue(launch_backend._TRUSTSTORE_INJECTED)
        self.assertEqual(stderr_absent.getvalue(), "")

    @unittest.skipUnless(
        _HAS_REAL_TRUSTSTORE and _HAS_REAL_URLLIB3 and _HAS_REAL_REQUESTS,
        "truststore, urllib3, and requests are required",
    )
    def test_windows_ssl_context_real_requests_deferred_import_when_truststore_skips_requests(
        self,
    ) -> None:
        # Pre-import stdlib modules whose import-time sys.platform checks load
        # Windows-only extensions (e.g. shutil -> _winapi on Linux) before
        # simulating win32, and restore sys.platform before importing requests.
        script = (
            "import importlib.metadata, importlib.resources, importlib.util, shutil, ssl, sys, types\n"
            "import truststore\n"
            "def inject_without_requests():\n"
            "    ssl.SSLContext = truststore.SSLContext\n"
            "    import urllib3.util.ssl_ as urllib3_ssl\n"
            "    urllib3_ssl.SSLContext = truststore.SSLContext\n"
            "truststore.inject_into_ssl = inject_without_requests\n"
            f"spec = importlib.util.spec_from_file_location('lb', {str(MODULE_PATH)!r})\n"
            "lb = importlib.util.module_from_spec(spec)\n"
            "spec.loader.exec_module(lb)\n"
            "orig_platform = sys.platform\n"
            "sys.platform = 'win32'\n"
            "try:\n"
            "    lb.os.environ.pop('SSL_CERT_FILE', None)\n"
            "    lb.os.environ.pop('SSL_CERT_DIR', None)\n"
            "    lb.configure_windows_safe_default_ssl_context()\n"
            "finally:\n"
            "    sys.platform = orig_platform\n"
            "assert lb._TRUSTSTORE_INJECTED, 'truststore injection should succeed'\n"
            "assert 'requests' not in sys.modules, 'requests should not be imported eagerly'\n"
            "import requests\n"
            "import requests.adapters as ra\n"
            "assert getattr(ra.HTTPAdapter.cert_verify, '_astrbot_windows_truststore_verify', False), 'deferred hook missed cert_verify'\n"
            "assert not isinstance(ra.__loader__, lb._PostImportHookLoader)\n"
            "conn = types.SimpleNamespace(cert_reqs=None, ca_certs='stale', ca_cert_dir='stale')\n"
            "ra.HTTPAdapter().cert_verify(conn, 'https://example.test/', True, None)\n"
            "assert conn.cert_reqs == 'CERT_REQUIRED' and conn.ca_certs is None and conn.ca_cert_dir is None\n"
        )
        result = subprocess.run(
            [sys.executable, "-c", script],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(
            result.returncode,
            0,
            f"subprocess failed:\nstdout={result.stdout}\nstderr={result.stderr}",
        )

    @unittest.skipUnless(
        _HAS_REAL_TRUSTSTORE and _HAS_REAL_URLLIB3 and _HAS_REAL_REQUESTS,
        "truststore, urllib3, and requests are required",
    )
    def test_windows_ssl_context_real_requests_and_urllib3_socket_wrap_isolation(
        self,
    ) -> None:
        import certifi
        import requests
        import requests.adapters as requests_adapters
        import requests.sessions as requests_sessions
        import truststore
        import urllib3
        import urllib3.connection as urllib3_conn
        import urllib3.util.ssl_ as urllib3_ssl

        orig_ssl_context = ssl.SSLContext
        saved_ts_attrs = {
            attr: getattr(truststore.SSLContext, attr)
            for attr in launch_backend._TRUSTSTORE_PATCHED_ATTRS
        }
        saved_urllib3_ssl_context = urllib3_ssl.SSLContext
        saved_urllib3_wrap = urllib3_ssl.ssl_wrap_socket
        saved_conn_match = urllib3_conn._ssl_wrap_socket_and_match_hostname
        saved_conn_wrap = urllib3_conn.ssl_wrap_socket
        saved_requests_cert_verify = requests_adapters.HTTPAdapter.cert_verify

        def cleanup_real_libs() -> None:
            truststore.extract_from_ssl()
            for attr, value in saved_ts_attrs.items():
                setattr(truststore.SSLContext, attr, value)
            urllib3_ssl.SSLContext = saved_urllib3_ssl_context
            urllib3_ssl.ssl_wrap_socket = saved_urllib3_wrap
            urllib3_conn._ssl_wrap_socket_and_match_hostname = saved_conn_match
            urllib3_conn.ssl_wrap_socket = saved_conn_wrap
            requests_adapters.HTTPAdapter.cert_verify = saved_requests_cert_verify

        self.addCleanup(cleanup_real_libs)

        class _CapturedWrap(Exception):
            pass

        def capture_wrap_context(invoke: object) -> ssl.SSLContext:
            captured: list[ssl.SSLContext] = []

            def fake_wrap_impl(
                sock: object,
                ssl_context: ssl.SSLContext,
                tls_in_tls: bool,
                server_hostname: str | None = None,
            ) -> object:
                captured.append(ssl_context)
                raise _CapturedWrap()

            dummy_sock = socket.socket()
            try:
                with (
                    mock.patch.object(
                        urllib3_conn.HTTPSConnection,
                        "_new_conn",
                        return_value=dummy_sock,
                    ),
                    mock.patch.object(
                        urllib3_ssl,
                        "_ssl_wrap_socket_impl",
                        side_effect=fake_wrap_impl,
                    ),
                ):
                    try:
                        invoke()  # type: ignore[operator]
                    except _CapturedWrap:
                        pass
            finally:
                dummy_sock.close()

            self.assertEqual(
                len(captured),
                1,
                "expected exactly one SSL context to reach socket wrapping",
            )
            return captured[0]

        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "test-ca.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")

            with (
                mock.patch.object(launch_backend.sys, "platform", "win32"),
                mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                    clear=False,
                ),
                mock.patch.object(
                    orig_ssl_context,
                    "load_default_certs",
                    autospec=True,
                    return_value=None,
                ) as load_default_spy,
            ):
                launch_backend.configure_windows_safe_default_ssl_context()

                # 1. Default urllib3 connection (no custom CA) uses truststore.
                default_urllib3_ctx = capture_wrap_context(
                    lambda: urllib3.PoolManager().request(
                        "GET", "https://example.test/", retries=False
                    )
                )

                # 2. Explicit urllib3 ca_certs / ca_cert_dir / ca_cert_data stay on original stdlib.
                urllib3_ca_file_ctx = capture_wrap_context(
                    lambda: urllib3.PoolManager(ca_certs=str(ca_file)).request(
                        "GET", "https://example.test/", retries=False
                    )
                )
                urllib3_ca_dir_ctx = capture_wrap_context(
                    lambda: urllib3.PoolManager(ca_cert_dir=temp_dir).request(
                        "GET", "https://example.test/", retries=False
                    )
                )
                urllib3_ca_data_ctx = capture_wrap_context(
                    lambda: urllib3.PoolManager(ca_cert_data=TEST_CA_PEM).request(
                        "GET", "https://example.test/", retries=False
                    )
                )

                # 3. Requests default verify=True stays on truststore, while explicit
                #    verify=path / verify=certifi.where() / REQUESTS_CA_BUNDLE stay on stdlib.
                def run_requests_with_verify(
                    verify: object, *, trust_env: bool = False
                ) -> None:
                    session = requests.Session()
                    session.trust_env = trust_env
                    try:
                        session.get("https://example.test/", verify=verify)
                    finally:
                        session.close()

                requests_default_ctx = capture_wrap_context(
                    lambda: run_requests_with_verify(True)
                )
                requests_ca_file_ctx = capture_wrap_context(
                    lambda: run_requests_with_verify(str(ca_file))
                )
                requests_ca_dir_ctx = capture_wrap_context(
                    lambda: run_requests_with_verify(temp_dir)
                )
                requests_certifi_explicit_ctx = capture_wrap_context(
                    lambda: run_requests_with_verify(certifi.where())
                )
                with (
                    mock.patch.dict(
                        launch_backend.os.environ,
                        {"REQUESTS_CA_BUNDLE": str(ca_file), "CURL_CA_BUNDLE": ""},
                        clear=False,
                    ),
                    mock.patch.object(
                        requests_sessions, "get_environ_proxies", return_value={}
                    ),
                ):
                    requests_env_bundle_ctx = capture_wrap_context(
                        lambda: run_requests_with_verify(True, trust_env=True)
                    )

                # Verify real HTTPAdapter.cert_verify never writes CERT_NONE onto the
                # shared conn object for verify=True (none, valid mTLS cert, or missing cert).
                class _RealSpyConn:
                    def __init__(self) -> None:
                        self._cert_reqs = "CERT_REQUIRED"
                        self.cert_reqs_history: list[object] = []
                        self.ca_certs: object = None
                        self.ca_cert_dir: object = None
                        self.cert_file: object = None
                        self.key_file: object = None

                    @property
                    def cert_reqs(self) -> object:
                        return self._cert_reqs

                    @cert_reqs.setter
                    def cert_reqs(self, value: object) -> None:
                        self.cert_reqs_history.append(value)
                        self._cert_reqs = value

                real_adapter = requests_adapters.HTTPAdapter()
                spy_no_cert = _RealSpyConn()
                real_adapter.cert_verify(spy_no_cert, "https://example.test/", True, None)
                self.assertEqual(spy_no_cert.cert_reqs, "CERT_REQUIRED")
                self.assertNotIn("CERT_NONE", spy_no_cert.cert_reqs_history)

                spy_valid_cert = _RealSpyConn()
                real_adapter.cert_verify(
                    spy_valid_cert, "https://example.test/", True, str(ca_file)
                )
                self.assertEqual(spy_valid_cert.cert_reqs, "CERT_REQUIRED")
                self.assertEqual(spy_valid_cert.cert_file, str(ca_file))
                self.assertNotIn("CERT_NONE", spy_valid_cert.cert_reqs_history)

                spy_missing_cert = _RealSpyConn()
                with self.assertRaises(OSError):
                    real_adapter.cert_verify(
                        spy_missing_cert,
                        "https://example.test/",
                        True,
                        str(Path(temp_dir) / "does-not-exist.pem"),
                    )
                self.assertEqual(spy_missing_cert.cert_reqs, "CERT_REQUIRED")
                self.assertNotIn("CERT_NONE", spy_missing_cert.cert_reqs_history)

                # 4. Direct truststore.SSLContext + load_verify_locations() bypasses
                #    truststore._api._verify_peercerts at wrap_socket() / wrap_bio()
                #    and delegates get_ca_certs() / cert_store_stats() to _ctx.
                direct_custom_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                self.assertIs(type(direct_custom_ctx), truststore.SSLContext)
                with self.assertRaises(NotImplementedError):
                    direct_custom_ctx.cert_store_stats()
                with self.assertRaises(NotImplementedError):
                    direct_custom_ctx.get_ca_certs()
                direct_custom_ctx.load_verify_locations(cafile=str(ca_file))
                self.assertIs(direct_custom_ctx._ctx.sslsocket_class, ssl.SSLSocket)
                self.assertIs(direct_custom_ctx._ctx.sslobject_class, ssl.SSLObject)
                self.assertEqual(direct_custom_ctx.cert_store_stats()["x509_ca"], 1)
                self.assertEqual(len(direct_custom_ctx.get_ca_certs()), 1)
                bio_in = ssl.MemoryBIO()
                bio_out = ssl.MemoryBIO()
                wrapped_bio = direct_custom_ctx.wrap_bio(
                    bio_in, bio_out, server_hostname="example.test"
                )
                self.assertIs(type(wrapped_bio), ssl.SSLObject)
                self.assertIs(type(wrapped_bio.context), orig_ssl_context)

                # 5. Post-injection stale/nonexistent SSL_CERT_FILE does not crash
                #    ssl.create_default_context() and stays on truststore.
                stale_file = str(Path(temp_dir) / "stale-nonexistent.pem")
                stderr_stale = io.StringIO()
                with (
                    mock.patch.dict(
                        launch_backend.os.environ,
                        {"SSL_CERT_FILE": stale_file, "SSL_CERT_DIR": ""},
                        clear=False,
                    ),
                    contextlib.redirect_stderr(stderr_stale),
                ):
                    stale_env_ctx = ssl.create_default_context()
                self.assertIs(type(stale_env_ctx), truststore.SSLContext)
                self.assertIn("ignoring SSL_CERT_FILE=", stderr_stale.getvalue())

        self.assertIs(type(default_urllib3_ctx), truststore.SSLContext)
        self.assertIs(type(requests_default_ctx), truststore.SSLContext)
        for explicit_ctx in (
            urllib3_ca_file_ctx,
            urllib3_ca_dir_ctx,
            urllib3_ca_data_ctx,
            requests_ca_file_ctx,
            requests_ca_dir_ctx,
            requests_certifi_explicit_ctx,
            requests_env_bundle_ctx,
        ):
            self.assertIs(type(explicit_ctx), orig_ssl_context)
            self.assertNotIsInstance(explicit_ctx, truststore.SSLContext)
        for single_ca_ctx in (
            urllib3_ca_file_ctx,
            urllib3_ca_data_ctx,
            requests_ca_file_ctx,
            requests_env_bundle_ctx,
        ):
            self.assertEqual(single_ca_ctx.cert_store_stats()["x509_ca"], 1)
        self.assertGreater(
            requests_certifi_explicit_ctx.cert_store_stats()["x509_ca"], 1
        )

        load_default_spy.assert_not_called()

    def test_windows_ssl_context_explicit_env_covers_https_alias_and_direct_client_contexts(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext
        orig_load_verify_locations = orig_ssl_context.load_verify_locations

        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "test-ca.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")

            for env_patch, expected_cafile, expected_capath, expected_ca_count in (
                (
                    {"SSL_CERT_FILE": str(ca_file), "SSL_CERT_DIR": ""},
                    str(ca_file),
                    None,
                    1,
                ),
                (
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": temp_dir},
                    None,
                    temp_dir,
                    0,
                ),
                (
                    {"SSL_CERT_FILE": str(ca_file), "SSL_CERT_DIR": temp_dir},
                    str(ca_file),
                    temp_dir,
                    1,
                ),
            ):
                with self.subTest(env_patch=env_patch):
                    # Reset ssl globals between subtests.
                    ssl.SSLContext = orig_ssl_context
                    ssl.create_default_context = (
                        launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT
                        or ssl.create_default_context
                    )
                    ssl._create_default_https_context = ssl.create_default_context
                    launch_backend._ORIGINAL_SSL_CONTEXT = None
                    launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
                    launch_backend._ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
                    launch_backend._TRUSTSTORE_INJECTED = False

                    fake_urllib3_ssl = types.SimpleNamespace(
                        SSLContext=orig_ssl_context
                    )
                    fake_truststore = mock.Mock()

                    with mock.patch.object(launch_backend.sys, "platform", "win32"):
                        with mock.patch.dict(
                            launch_backend.os.environ, env_patch, clear=False
                        ):
                            with mock.patch.dict(
                                "sys.modules",
                                {
                                    "truststore": fake_truststore,
                                    "certifi": None,
                                    "urllib3.util.ssl_": fake_urllib3_ssl,
                                },
                            ):
                                load_verify_calls: list[
                                    tuple[
                                        object,
                                        object,
                                        object,
                                        object,
                                    ]
                                ] = []

                                def spy_load_verify_locations(
                                    ctx: ssl.SSLContext,
                                    cafile: object = None,
                                    capath: object = None,
                                    cadata: object = None,
                                ) -> None:
                                    load_verify_calls.append(
                                        (ctx, cafile, capath, cadata)
                                    )
                                    orig_load_verify_locations(
                                        ctx, cafile, capath, cadata
                                    )

                                with mock.patch.object(
                                    orig_ssl_context,
                                    "load_default_certs",
                                    autospec=True,
                                    return_value=None,
                                ) as load_default_spy:
                                    with mock.patch.object(
                                        orig_ssl_context,
                                        "load_verify_locations",
                                        spy_load_verify_locations,
                                    ):
                                        launch_backend.configure_windows_safe_default_ssl_context()

                                        default_ctx = ssl.create_default_context()
                                        https_conn = http.client.HTTPSConnection(
                                            "localhost"
                                        )
                                        direct_client_ctx = ssl.SSLContext(
                                            ssl.PROTOCOL_TLS_CLIENT
                                        )
                                        direct_client_ctx.minimum_version = (
                                            ssl.TLSVersion.TLSv1_2
                                        )
                                        direct_client_ctx.options |= (
                                            ssl.OP_NO_COMPRESSION
                                        )
                                        direct_client_ctx.verify_mode = (
                                            ssl.CERT_REQUIRED
                                        )
                                        direct_client_ctx.check_hostname = True
                                        direct_client_ctx.load_default_certs()

                                        urllib3_client_ctx = (
                                            fake_urllib3_ssl.SSLContext(
                                                ssl.PROTOCOL_TLS_CLIENT
                                            )
                                        )
                                        urllib3_client_ctx.load_default_certs(
                                            ssl.Purpose.SERVER_AUTH
                                        )

                                        # Client paths must not enter the original
                                        # Windows default cert loader.
                                        load_default_spy.assert_not_called()

                                        # Server contexts and CLIENT_AUTH retain
                                        # existing stdlib behavior.
                                        server_default_ctx = (
                                            ssl.create_default_context(
                                                ssl.Purpose.CLIENT_AUTH
                                            )
                                        )
                                        server_direct_ctx = ssl.SSLContext(
                                            ssl.PROTOCOL_TLS_SERVER
                                        )
                                        server_direct_ctx.load_default_certs(
                                            ssl.Purpose.CLIENT_AUTH
                                        )
                                        server_direct_ctx.load_default_certs()
                                        direct_client_ctx.load_default_certs(
                                            ssl.Purpose.CLIENT_AUTH
                                        )

                    fake_truststore.inject_into_ssl.assert_not_called()
                    self.assertFalse(launch_backend._TRUSTSTORE_INJECTED)
                    self.assertIs(type(default_ctx), orig_ssl_context)
                    self.assertIs(type(https_conn._context), orig_ssl_context)
                    self.assertIs(type(server_default_ctx), orig_ssl_context)
                    self.assertIs(type(server_direct_ctx), orig_ssl_context)
                    self.assertIsInstance(direct_client_ctx, ssl.SSLContext)
                    self.assertIsInstance(direct_client_ctx, orig_ssl_context)
                    self.assertIsInstance(urllib3_client_ctx, orig_ssl_context)

                    for client_ctx in (
                        default_ctx,
                        https_conn._context,
                        direct_client_ctx,
                        urllib3_client_ctx,
                    ):
                        self.assertEqual(
                            client_ctx.cert_store_stats()["x509_ca"],
                            expected_ca_count,
                        )

                    self.assertEqual(
                        load_verify_calls[:4],
                        [
                            (default_ctx, expected_cafile, expected_capath, None),
                            (
                                https_conn._context,
                                expected_cafile,
                                expected_capath,
                                None,
                            ),
                            (
                                direct_client_ctx,
                                expected_cafile,
                                expected_capath,
                                None,
                            ),
                            (
                                urllib3_client_ctx,
                                expected_cafile,
                                expected_capath,
                                None,
                            ),
                        ],
                    )
                    self.assertEqual(
                        load_default_spy.call_args_list,
                        [
                            mock.call(server_direct_ctx, ssl.Purpose.CLIENT_AUTH),
                            mock.call(server_direct_ctx),
                            mock.call(direct_client_ctx, ssl.Purpose.CLIENT_AUTH),
                        ],
                    )

    @unittest.skipUnless(_HAS_REAL_URLLIB3, "urllib3 not installed")
    def test_windows_ssl_context_explicit_env_covers_real_urllib3_context(self) -> None:
        import urllib3.util.ssl_ as urllib3_ssl

        orig_ssl_context = ssl.SSLContext
        saved_urllib3_ssl_context = urllib3_ssl.SSLContext
        self.addCleanup(
            setattr, urllib3_ssl, "SSLContext", saved_urllib3_ssl_context
        )

        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "test-ca.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")

            with mock.patch.object(launch_backend.sys, "platform", "win32"):
                with mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": str(ca_file), "SSL_CERT_DIR": ""},
                    clear=False,
                ):
                    with mock.patch.dict(
                        "sys.modules", {"truststore": None, "certifi": None}
                    ):
                        with mock.patch.object(
                            orig_ssl_context,
                            "load_default_certs",
                            autospec=True,
                            return_value=None,
                        ) as load_default_spy:
                            launch_backend.configure_windows_safe_default_ssl_context()
                            ctx = urllib3_ssl.create_urllib3_context()
                            ctx.load_default_certs()

        self.assertIsInstance(ctx, orig_ssl_context)
        self.assertEqual(ctx.cert_store_stats()["x509_ca"], 1)
        load_default_spy.assert_not_called()

    def test_windows_ssl_context_certifi_fallback_covers_https_alias_and_direct_client_contexts(
        self,
    ) -> None:
        orig_ssl_context = ssl.SSLContext
        orig_load_verify_locations = orig_ssl_context.load_verify_locations

        with tempfile.TemporaryDirectory() as temp_dir:
            ca_file = Path(temp_dir) / "certifi.pem"
            ca_file.write_text(TEST_CA_PEM, encoding="ascii")
            fake_certifi = mock.Mock()
            fake_certifi.where.return_value = str(ca_file)
            fake_urllib3_ssl = types.SimpleNamespace(SSLContext=orig_ssl_context)
            load_verify_calls: list[tuple[object, object, object, object]] = []

            def spy_load_verify_locations(
                ctx: ssl.SSLContext,
                cafile: object = None,
                capath: object = None,
                cadata: object = None,
            ) -> None:
                load_verify_calls.append((ctx, cafile, capath, cadata))
                orig_load_verify_locations(ctx, cafile, capath, cadata)

            with mock.patch.object(launch_backend.sys, "platform", "win32"):
                with mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                    clear=False,
                ):
                    with mock.patch.dict(
                        "sys.modules",
                        {
                            "truststore": None,
                            "certifi": fake_certifi,
                            "urllib3.util.ssl_": fake_urllib3_ssl,
                        },
                    ):
                        with mock.patch.object(
                            orig_ssl_context,
                            "load_default_certs",
                            autospec=True,
                            return_value=None,
                        ) as load_default_spy:
                            with mock.patch.object(
                                orig_ssl_context,
                                "load_verify_locations",
                                spy_load_verify_locations,
                            ):
                                launch_backend.configure_windows_safe_default_ssl_context()

                                default_ctx = ssl.create_default_context()
                                https_conn = http.client.HTTPSConnection("localhost")
                                direct_client_ctx = ssl.SSLContext(
                                    ssl.PROTOCOL_TLS_CLIENT
                                )
                                direct_client_ctx.load_default_certs()
                                urllib3_client_ctx = fake_urllib3_ssl.SSLContext(
                                    ssl.PROTOCOL_TLS_CLIENT
                                )
                                urllib3_client_ctx.load_default_certs()

                                load_default_spy.assert_not_called()

                                server_direct_ctx = ssl.SSLContext(
                                    ssl.PROTOCOL_TLS_SERVER
                                )
                                server_direct_ctx.load_default_certs(
                                    ssl.Purpose.CLIENT_AUTH
                                )

        for client_ctx in (
            default_ctx,
            https_conn._context,
            direct_client_ctx,
            urllib3_client_ctx,
        ):
            self.assertEqual(client_ctx.cert_store_stats()["x509_ca"], 1)
        self.assertIs(type(server_direct_ctx), orig_ssl_context)
        self.assertEqual(
            load_verify_calls[:4],
            [
                (default_ctx, str(ca_file), None, None),
                (https_conn._context, str(ca_file), None, None),
                (direct_client_ctx, str(ca_file), None, None),
                (urllib3_client_ctx, str(ca_file), None, None),
            ],
        )
        load_default_spy.assert_called_once_with(
            server_direct_ctx, ssl.Purpose.CLIENT_AUTH
        )

    def test_windows_ssl_context_preserves_custom_https_context_alias(self) -> None:
        custom_https_factory = mock.Mock()
        fake_certifi = mock.Mock()
        fake_certifi.where.return_value = "certifi.pem"

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.ssl,
                    "_create_default_https_context",
                    custom_https_factory,
                ):
                    with mock.patch.dict(
                        "sys.modules",
                        {"truststore": None, "certifi": fake_certifi},
                    ):
                        launch_backend.configure_windows_safe_default_ssl_context()
                        self.assertIs(
                            launch_backend.ssl._create_default_https_context,
                            custom_https_factory,
                        )

    def test_windows_ssl_context_falls_back_to_certifi_on_non_import_error_during_truststore_import(
        self,
    ) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_certifi = mock.Mock()
        fake_certifi.where.return_value = "certifi.pem"
        real_import = builtins.__import__

        def failing_import(
            name: str,
            globals_dict: object = None,
            locals_dict: object = None,
            fromlist: tuple[str, ...] = (),
            level: int = 0,
        ) -> object:
            if name == "truststore":
                raise RuntimeError("corrupt truststore module")
            return real_import(name, globals_dict, locals_dict, fromlist, level)

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": ""},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.ssl,
                    "create_default_context",
                    original_create_default_context,
                ):
                    with mock.patch.dict("sys.modules", {"certifi": fake_certifi}):
                        with mock.patch.object(
                            builtins, "__import__", side_effect=failing_import
                        ):
                            launch_backend.configure_windows_safe_default_ssl_context()
                            patched_context = (
                                launch_backend.ssl.create_default_context()
                            )

        self.assertFalse(launch_backend._TRUSTSTORE_INJECTED)
        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile="certifi.pem",
            capath=None,
            cadata=None,
        )

    def test_atomic_write_json_cleans_up_temp_file_when_replace_fails(self) -> None:
        with tempfile.TemporaryDirectory() as temp_dir:
            heartbeat_path = Path(temp_dir) / "heartbeat.json"
            temp_path = heartbeat_path.with_name(f"{heartbeat_path.name}.tmp")

            with mock.patch.object(
                Path,
                "replace",
                autospec=True,
                side_effect=OSError("replace failed"),
            ):
                with self.assertRaises(OSError):
                    launch_backend.atomic_write_json(
                        heartbeat_path,
                        {"pid": 42, "state": "starting", "updated_at_ms": 5000},
                    )

            self.assertFalse(temp_path.exists())

    def test_repeated_failures_warn_before_first_success(self) -> None:
        stop_event = mock.Mock()
        stop_event.wait.side_effect = [False, True]

        with mock.patch.object(
            launch_backend,
            "write_startup_heartbeat",
            side_effect=[False, False],
        ) as write_mock:
            launch_backend.heartbeat_loop(Path("/tmp/heartbeat.json"), 2.0, stop_event)

        self.assertEqual(
            [call.kwargs["warn_on_error"] for call in write_mock.call_args_list],
            [True, True],
        )

    def test_repeated_failures_after_success_are_suppressed(self) -> None:
        stop_event = mock.Mock()
        stop_event.wait.side_effect = [False, False, True]

        with mock.patch.object(
            launch_backend,
            "write_startup_heartbeat",
            side_effect=[True, False, False],
        ) as write_mock:
            launch_backend.heartbeat_loop(Path("/tmp/heartbeat.json"), 2.0, stop_event)

        self.assertEqual(
            [call.kwargs["warn_on_error"] for call in write_mock.call_args_list],
            [True, True, False],
        )

    def test_stop_failure_still_warns_after_earlier_failure(self) -> None:
        stop_event = mock.Mock()
        thread = mock.Mock()
        register = mock.Mock()

        with mock.patch.object(
            launch_backend,
            "write_startup_heartbeat",
            return_value=False,
        ) as write_mock:
            with mock.patch.object(
                launch_backend,
                "resolve_startup_heartbeat_path",
                return_value=Path("/tmp/heartbeat.json"),
            ):
                with mock.patch.object(
                    launch_backend.threading, "Event", return_value=stop_event
                ):
                    with mock.patch.object(
                        launch_backend.threading, "Thread", return_value=thread
                    ):
                        with mock.patch.object(
                            launch_backend.atexit, "register", register
                        ):
                            launch_backend.start_startup_heartbeat()
                            thread.join.assert_not_called()
                            on_exit = register.call_args.args[0]
                            on_exit()

        thread.join.assert_called_once_with(
            timeout=launch_backend.STARTUP_HEARTBEAT_STOP_JOIN_TIMEOUT_SECONDS
        )
        self.assertEqual(
            [call.args[1] for call in write_mock.call_args_list],
            ["stopping"],
        )
        self.assertEqual(
            [call.kwargs["warn_on_error"] for call in write_mock.call_args_list],
            [True],
        )

    def test_start_startup_heartbeat_does_not_register_exit_handler_when_thread_start_fails(
        self,
    ) -> None:
        stop_event = mock.Mock()
        thread = mock.Mock()
        thread.start.side_effect = RuntimeError("thread start failed")
        register = mock.Mock()

        with mock.patch.object(
            launch_backend,
            "resolve_startup_heartbeat_path",
            return_value=Path("/tmp/heartbeat.json"),
        ):
            with mock.patch.object(
                launch_backend.threading, "Event", return_value=stop_event
            ):
                with mock.patch.object(
                    launch_backend.threading, "Thread", return_value=thread
                ):
                    with mock.patch.object(launch_backend.atexit, "register", register):
                        with self.assertRaises(RuntimeError):
                            launch_backend.start_startup_heartbeat()

        register.assert_not_called()


class WindowsShutdownWatcherTests(unittest.TestCase):
    def setUp(self) -> None:
        launch_backend._SHUTDOWN_REQUESTED.clear()

    def test_watch_windows_shutdown_event_ignores_timeout_and_triggers_once_on_signal(
        self,
    ) -> None:
        stop_event = launch_backend.threading.Event()
        on_shutdown = mock.Mock()

        # First verify timeout alone does NOT invoke on_shutdown.
        timeout_kernel32 = mock.Mock()

        def wait_timeout_then_stop(_handle: int, _timeout: int) -> int:
            stop_event.set()
            return launch_backend._WIN32_WAIT_TIMEOUT

        timeout_kernel32.WaitForSingleObject.side_effect = wait_timeout_then_stop
        with mock.patch.object(
            launch_backend,
            "_open_windows_shutdown_event",
            return_value=(timeout_kernel32, 88),
        ):
            launch_backend.watch_windows_shutdown_event(
                "Local\\AstrBotDesktopShutdown-timeout",
                stop_event,
                poll_timeout_ms=50,
                on_shutdown=on_shutdown,
            )

        on_shutdown.assert_not_called()
        timeout_kernel32.CloseHandle.assert_called_once_with(88)

        # Then verify timeout followed by signal invokes on_shutdown only on the signaled poll.
        stop_event = launch_backend.threading.Event()
        signal_kernel32 = mock.Mock()
        polls = 0

        def wait_timeout_then_signal(_handle: int, _timeout: int) -> int:
            nonlocal polls
            polls += 1
            if polls == 1:
                return launch_backend._WIN32_WAIT_TIMEOUT
            on_shutdown.assert_not_called()
            return launch_backend._WIN32_WAIT_OBJECT_0

        signal_kernel32.WaitForSingleObject.side_effect = wait_timeout_then_signal
        with mock.patch.object(
            launch_backend,
            "_open_windows_shutdown_event",
            return_value=(signal_kernel32, 99),
        ):
            launch_backend.watch_windows_shutdown_event(
                "Local\\AstrBotDesktopShutdown-test",
                stop_event,
                poll_timeout_ms=50,
                on_shutdown=on_shutdown,
            )

        self.assertEqual(polls, 2)
        on_shutdown.assert_called_once_with()
        signal_kernel32.CloseHandle.assert_called_once_with(99)

    def test_request_graceful_shutdown_handles_active_and_ignored_sigint(self) -> None:
        # 1. Active SIGINT handler is preferred.
        with mock.patch.object(
            launch_backend.signal,
            "getsignal",
            return_value=launch_backend.signal.default_int_handler,
        ):
            with mock.patch.object(
                launch_backend.signal, "raise_signal"
            ) as raise_signal:
                launch_backend.request_graceful_shutdown()

        self.assertTrue(launch_backend._SHUTDOWN_REQUESTED.is_set())
        raise_signal.assert_called_once_with(launch_backend.signal.SIGINT)

        # 2. When SIGINT is SIG_IGN, fall back to SIGBREAK (if callable) or async exception injection
        #    rather than _thread.interrupt_main() which Python discards for SIG_IGN.
        launch_backend._SHUTDOWN_REQUESTED.clear()
        sigbreak = getattr(launch_backend.signal, "SIGBREAK", None)
        if sigbreak is not None:
            def fake_getsignal_sigbreak(signum: int):
                if signum == launch_backend.signal.SIGINT:
                    return launch_backend.signal.SIG_IGN
                if signum == sigbreak:
                    return launch_backend._raise_keyboard_interrupt_signal_handler
                return launch_backend.signal.SIG_DFL

            with mock.patch.object(
                launch_backend.signal, "getsignal", side_effect=fake_getsignal_sigbreak
            ):
                with mock.patch.object(
                    launch_backend.signal, "raise_signal"
                ) as raise_signal:
                    launch_backend.request_graceful_shutdown()

            raise_signal.assert_called_once_with(sigbreak)

        # 3. When all candidate signals are ignored/default, inject KeyboardInterrupt directly.
        launch_backend._SHUTDOWN_REQUESTED.clear()
        with mock.patch.object(
            launch_backend.signal, "getsignal", return_value=launch_backend.signal.SIG_IGN
        ):
            with mock.patch.object(
                launch_backend,
                "_inject_main_thread_keyboard_interrupt",
                return_value=True,
            ) as inject_mock:
                with mock.patch.object(
                    launch_backend._thread, "interrupt_main"
                ) as interrupt_main_mock:
                    launch_backend.request_graceful_shutdown()

        inject_mock.assert_called_once_with()
        interrupt_main_mock.assert_not_called()

    def test_inject_main_thread_keyboard_interrupt_rollback_passes_null_py_object(
        self,
    ) -> None:
        calls: list[tuple[object, object]] = []

        class FakeSetAsyncExc:
            def __init__(self, result: int) -> None:
                self.argtypes = None
                self.restype = None
                self._result = result

            def __call__(self, tid: object, exc: object) -> int:
                calls.append((tid, exc))
                return self._result if len(calls) == 1 else 0

        fake_set_async_exc = FakeSetAsyncExc(result=2)
        with mock.patch.object(
            launch_backend.ctypes.pythonapi,
            "PyThreadState_SetAsyncExc",
            fake_set_async_exc,
        ):
            injected = launch_backend._inject_main_thread_keyboard_interrupt()

        self.assertFalse(injected)
        self.assertEqual(len(calls), 2)
        self.assertIs(calls[0][1].value, KeyboardInterrupt)
        rollback_exc = calls[1][1]
        self.assertIsInstance(rollback_exc, launch_backend.ctypes.py_object)
        self.assertIsNone(
            launch_backend.ctypes.c_void_p.from_buffer(rollback_exc).value
        )
        with self.assertRaises(ValueError):
            _ = rollback_exc.value

    def test_start_windows_shutdown_watcher_pops_env_var_and_main_catches_early_interrupt(
        self,
    ) -> None:
        thread = mock.Mock()
        register = mock.Mock()
        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {launch_backend.SHUTDOWN_EVENT_ENV: "Local\\AstrBotDesktopShutdown-abc"},
                clear=False,
            ):
                with mock.patch.object(
                    launch_backend.threading, "Thread", return_value=thread
                ):
                    with mock.patch.object(
                        launch_backend.atexit, "register", register
                    ):
                        with mock.patch.object(
                            launch_backend, "_install_windows_shutdown_signal_handler"
                        ) as install_handler:
                            launch_backend.start_windows_shutdown_watcher()
                            self.assertNotIn(
                                launch_backend.SHUTDOWN_EVENT_ENV,
                                launch_backend.os.environ,
                            )

        install_handler.assert_called_once_with()
        thread.start.assert_called_once_with()
        register.assert_called_once()

        # Verify expected shutdown arriving before runpy.run_path exits cleanly without traceback.
        def trigger_early_interrupt() -> None:
            launch_backend._SHUTDOWN_REQUESTED.set()
            raise KeyboardInterrupt

        with mock.patch.object(launch_backend, "configure_stdio_utf8"):
            with mock.patch.object(launch_backend, "configure_windows_dll_search_path"):
                with mock.patch.object(launch_backend, "preload_windows_runtime_dlls"):
                    with mock.patch.object(
                        launch_backend, "configure_windows_safe_default_ssl_context"
                    ):
                        with mock.patch.object(launch_backend, "start_startup_heartbeat"):
                            with mock.patch.object(
                                launch_backend, "start_windows_shutdown_watcher"
                            ):
                                with mock.patch.object(
                                    launch_backend,
                                    "configure_runtime_core_lock_path",
                                    side_effect=trigger_early_interrupt,
                                ):
                                    with mock.patch.object(
                                        launch_backend.runpy, "run_path"
                                    ) as run_path_mock:
                                        launch_backend.main()

        run_path_mock.assert_not_called()


if __name__ == "__main__":
    unittest.main()
