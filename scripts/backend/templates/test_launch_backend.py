import importlib.util
import ssl
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock


MODULE_PATH = Path(__file__).with_name("launch_backend.py")
SPEC = importlib.util.spec_from_file_location("launch_backend_under_test", MODULE_PATH)
if SPEC is None or SPEC.loader is None:
    raise RuntimeError(f"Cannot load launch_backend module from {MODULE_PATH}")
launch_backend = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(launch_backend)


class StartupHeartbeatTests(unittest.TestCase):
    def setUp(self) -> None:
        launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None
        launch_backend._ORIGINAL_TRUSTSTORE_LOAD_DEFAULT_CERTS = None
        launch_backend._TRUSTSTORE_INJECTED = False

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
        fake_ctx = mock.Mock(spec=ssl.SSLContext)
        fake_ctx.load_default_certs = mock.Mock()
        fake_ssl_cls = mock.Mock(return_value=fake_ctx)
        orig_load_default_certs = mock.Mock()

        class FakeTruststoreSSLContext:
            load_default_certs = orig_load_default_certs

        fake_truststore = types.SimpleNamespace(
            SSLContext=FakeTruststoreSSLContext,
            inject_into_ssl=mock.Mock(),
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
                    with mock.patch.object(launch_backend.ssl, "SSLContext", fake_ssl_cls):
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
                            ts_instance = FakeTruststoreSSLContext()
                            ts_instance.load_default_certs(ssl.Purpose.SERVER_AUTH)
                            orig_load_default_certs.assert_not_called()
                            ts_instance.load_default_certs(ssl.Purpose.CLIENT_AUTH)
                            orig_load_default_certs.assert_called_once_with(
                                ts_instance, ssl.Purpose.CLIENT_AUTH
                            )

        fake_truststore.inject_into_ssl.assert_called_once_with()
        self.assertTrue(launch_backend._TRUSTSTORE_INJECTED)
        self.assertIs(first_patched, second_patched)
        self.assertIsNotNone(launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT)
        self.assertIs(ctx, fake_ctx)
        fake_ssl_cls.assert_called_once_with(ssl.PROTOCOL_TLS_CLIENT)
        self.assertEqual(fake_ctx.verify_mode, ssl.CERT_REQUIRED)
        self.assertTrue(fake_ctx.check_hostname)
        fake_ctx.load_default_certs.assert_not_called()
        original_create_default_context.assert_not_called()
        fake_certifi.where.assert_not_called()

    def test_windows_ssl_context_truststore_path_still_forwards_explicit_ca_and_client_auth(
        self,
    ) -> None:
        sentinel_context = mock.Mock(spec=ssl.SSLContext)
        original_create_default_context = mock.Mock(return_value=sentinel_context)
        fake_truststore = types.SimpleNamespace(
            SSLContext=type("FakeTruststoreSSLContext", (), {"load_default_certs": lambda self, purpose=ssl.Purpose.SERVER_AUTH: None}),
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
        ):
            with self.subTest(env_patch=env_patch):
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
