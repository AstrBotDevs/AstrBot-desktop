import importlib.util
import ssl
import tempfile
import unittest
from pathlib import Path
from unittest import mock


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
        launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT = None

    def test_windows_ssl_context_patch_uses_certifi_with_original_context(self) -> None:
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
                with mock.patch.dict("sys.modules", {"certifi": fake_certifi}):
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
                with mock.patch.dict("sys.modules", {"certifi": fake_certifi}):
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
                with mock.patch.dict("sys.modules", {"certifi": fake_certifi}):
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

        with mock.patch.object(launch_backend.sys, "platform", "linux"):
            launch_backend.configure_windows_safe_default_ssl_context()

        self.assertIs(
            launch_backend.ssl.create_default_context, original_create_default_context
        )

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
                with mock.patch.dict("sys.modules", {"certifi": fake_certifi}):
                    launch_backend.configure_windows_safe_default_ssl_context()
                    first_patched = launch_backend.ssl.create_default_context
                    launch_backend.configure_windows_safe_default_ssl_context()
                    second_patched = launch_backend.ssl.create_default_context

        self.assertIs(first_patched, second_patched)
        self.assertIsNotNone(launch_backend._ORIGINAL_CREATE_DEFAULT_CONTEXT)

    def test_windows_ssl_context_patch_handles_certifi_import_error(self) -> None:
        with mock.patch.object(launch_backend.sys, "platform", "win32"):
            with mock.patch.dict("sys.modules", {"certifi": None}):
                original = launch_backend.ssl.create_default_context
                launch_backend.configure_windows_safe_default_ssl_context()
                self.assertIs(launch_backend.ssl.create_default_context, original)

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
