import builtins
import contextlib
import http.client
import importlib.util
import ssl
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

_HAS_REAL_TRUSTSTORE = importlib.util.find_spec("truststore") is not None
_HAS_REAL_URLLIB3 = importlib.util.find_spec("urllib3") is not None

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
        requests_adapters = sys.modules.get("requests.adapters")
        saved_requests_preloaded = (
            getattr(requests_adapters, "_preloaded_ssl_context", launch_backend._UNSET)
            if requests_adapters is not None
            else launch_backend._UNSET
        )
        truststore_mod = sys.modules.get("truststore")
        truststore_ctx_cls = (
            getattr(truststore_mod, "SSLContext", None)
            if truststore_mod is not None
            else None
        )
        saved_truststore_load = (
            getattr(truststore_ctx_cls, "load_default_certs", launch_backend._UNSET)
            if truststore_ctx_cls is not None
            else launch_backend._UNSET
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

            cur_truststore_mod = sys.modules.get("truststore")
            cur_truststore_ctx_cls = (
                getattr(cur_truststore_mod, "SSLContext", None)
                if cur_truststore_mod is not None
                else None
            )
            if (
                cur_truststore_ctx_cls is not None
                and saved_truststore_load is not launch_backend._UNSET
            ):
                setattr(
                    cur_truststore_ctx_cls,
                    "load_default_certs",
                    saved_truststore_load,
                )

            launch_backend._ORIGINAL_SSL_CONTEXT = None
            launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
            launch_backend._ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
            launch_backend._ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = None
            launch_backend._TRUSTSTORE_INJECTED = False
            launch_backend._SSL_DISPATCH_STATE.force_original_depth = 0

        self.addCleanup(restore_ssl_state)
        launch_backend._ORIGINAL_SSL_CONTEXT = None
        launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
        launch_backend._ORIGINAL_CREATE_DEFAULT_HTTPS_CONTEXT = None
        launch_backend._ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = None
        launch_backend._TRUSTSTORE_INJECTED = False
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

        def fake_inject_into_ssl() -> None:
            launch_backend.ssl.SSLContext = FakeTruststoreSSLContext

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(side_effect=fake_inject_into_ssl),
        )
        fake_certifi = mock.Mock()
        original_create_default_context = mock.Mock(
            side_effect=AssertionError("must not call unguarded default context loader")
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
        self.assertIs(first_patched, second_patched)
        self.assertIsNotNone(launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT)
        self.assertIs(type(ctx), FakeTruststoreSSLContext)
        self.assertEqual(created_truststore_protocols, [ssl.PROTOCOL_TLS_CLIENT])
        self.assertEqual(created_orig_protocols, [])
        self.assertEqual(ctx.verify_mode, ssl.CERT_REQUIRED)
        self.assertTrue(ctx.check_hostname)
        original_create_default_context.assert_not_called()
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
        for env_patch, expected_cafile, expected_capath in (
            (
                {"SSL_CERT_FILE": "custom-bundle.pem", "SSL_CERT_DIR": ""},
                "custom-bundle.pem",
                None,
            ),
            (
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": "/custom/certs"},
                None,
                "/custom/certs",
            ),
            (
                {"SSL_CERT_FILE": "custom-bundle.pem", "SSL_CERT_DIR": "/custom/certs"},
                "custom-bundle.pem",
                "/custom/certs",
            ),
            (
                {"SSL_CERT_FILE": "  custom-bundle.pem  ", "SSL_CERT_DIR": ""},
                "  custom-bundle.pem  ",
                None,
            ),
            (
                {"SSL_CERT_FILE": "", "SSL_CERT_DIR": "  /custom/certs  "},
                None,
                "  /custom/certs  ",
            ),
        ):
            with self.subTest(env_patch=env_patch):
                launch_backend._ORIGINAL_SSL_CONTEXT = None
                launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
                launch_backend._TRUSTSTORE_INJECTED = False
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

        orig_ts_load_default_certs = FakeTruststoreSSLContext.load_default_certs
        late_urllib3_ssl = types.SimpleNamespace(SSLContext=FakeTruststoreSSLContext)
        late_requests_adapters = types.SimpleNamespace(
            _preloaded_ssl_context=FakeTruststoreSSLContext(ssl.PROTOCOL_TLS_CLIENT)
        )

        def inject_that_loads_consumers() -> None:
            launch_backend.ssl.SSLContext = FakeTruststoreSSLContext
            launch_backend.sys.modules["urllib3.util.ssl_"] = late_urllib3_ssl
            launch_backend.sys.modules["requests.adapters"] = late_requests_adapters

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(side_effect=inject_that_loads_consumers),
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
                        launch_backend.ssl, "SSLContext", orig_ssl_context
                    ):
                        with mock.patch.object(
                            launch_backend,
                            "_install_client_only_ssl_context",
                            side_effect=RuntimeError("wrapper install failed"),
                        ):
                            with mock.patch.dict(
                                "sys.modules",
                                {"truststore": fake_truststore, "certifi": fake_certifi},
                            ):
                                launch_backend.sys.modules.pop("urllib3.util.ssl_", None)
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
        self.assertIsInstance(urllib3_client_ctx, orig_ssl_context)
        self.assertNotIsInstance(urllib3_client_ctx, FakeTruststoreSSLContext)
        self.assertIsNone(late_requests_adapters._preloaded_ssl_context)
        self.assertIs(
            FakeTruststoreSSLContext.load_default_certs, orig_ts_load_default_certs
        )
        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile="certifi.pem",
            capath=None,
            cadata=None,
        )

    def test_windows_ssl_context_certifi_fallback_respects_ssl_cert_env(self) -> None:
        for env_key, env_val, expected_cafile, expected_capath in (
            ("SSL_CERT_FILE", "custom-bundle.pem", "custom-bundle.pem", None),
            ("SSL_CERT_DIR", "/custom/certs", None, "/custom/certs"),
        ):
            with self.subTest(env_key=env_key):
                launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
                launch_backend._TRUSTSTORE_INJECTED = False
                sentinel_context = mock.Mock(spec=ssl.SSLContext)
                original_create_default_context = mock.Mock(
                    return_value=sentinel_context
                )
                fake_certifi = mock.Mock()
                env_patch = {"SSL_CERT_FILE": "", "SSL_CERT_DIR": "", env_key: env_val}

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

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict(
                launch_backend.os.environ,
                {"SSL_CERT_FILE": "corp-ca.pem", "SSL_CERT_DIR": ""},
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
                        patched_context = launch_backend.ssl.create_default_context()

        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile="corp-ca.pem",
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

        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.object(launch_backend.sys, "flags", isolated_flags):
                with mock.patch.dict(
                    launch_backend.os.environ,
                    {"SSL_CERT_FILE": "isolated-ca.pem", "SSL_CERT_DIR": ""},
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
                            patched_context = (
                                launch_backend.ssl.create_default_context()
                            )

        fake_truststore.inject_into_ssl.assert_not_called()
        self.assertIs(patched_context, sentinel_context)
        original_create_default_context.assert_called_once_with(
            ssl.Purpose.SERVER_AUTH,
            cafile="isolated-ca.pem",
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
        saved_ts_load = truststore.SSLContext.load_default_certs

        def cleanup_real_truststore() -> None:
            truststore.extract_from_ssl()
            truststore.SSLContext.load_default_certs = saved_ts_load

        self.addCleanup(cleanup_real_truststore)

        self._assert_real_factory_explicit_ca_isolation(
            orig_ssl_context=orig_ssl_context,
            expected_truststore_cls=truststore.SSLContext,
        )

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


if __name__ == "__main__":
    unittest.main()
