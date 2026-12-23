#!/usr/bin/python3 -I
"""Offline tests: never run the host package manager."""

import json
import os
import time
from pathlib import Path
import runpy
import unittest


class UpdatesTest(unittest.TestCase):
    def setUp(self):
        script = Path(__file__).with_name('rusti-updates')
        self.assertTrue(script.is_file(), 'missing updates producer')
        self.widget = runpy.run_path(str(script))['widget']

    def test_available(self):
        data = self.widget(0, b'linux 6.1-1 -> 6.2-2\n')
        self.assertEqual((data['text'], data['class']), ('1', 'new'))
        self.assertEqual(data['panel']['sections'], [
            {'title': 'linux', 'summary': '6.1-1 → 6.2-2'}])

    def test_only_clean_exit_two_means_up_to_date(self):
        self.assertEqual(self.widget(2, b'')['text'], '0')
        for code, output in [(1, b''), (124, b''), (0, b''), (2, b'error'),
                             (0, b'a 1 -> 2\nprivate error\n'), (0, b'\xff')]:
            data = self.widget(code, output)
            self.assertEqual((data['text'], data['class']), ('?', 'unavailable'))
            self.assertNotIn('private', json.dumps(data))

    def test_bounded_panel_exact_total(self):
        rows = [f"pkg{i}{'a'*80} 1:1-1 -> {'2'*100}-1\n" for i in range(120)]
        data = self.widget(0, ''.join(rows).encode())
        self.assertEqual(data['text'], '99+')
        self.assertIn('120', data['tooltip'])
        self.assertIn('120', data['panel']['subtitle'])
        self.assertEqual(len(data['panel']['sections']), 16)
        for row in data['panel']['sections']:
            self.assertLessEqual(len(row['title'].encode()), 64)
            self.assertLessEqual(len(row['summary'].encode()), 96)
        self.assertLess(len(json.dumps(data)), 8192)


class ProducerTest(unittest.TestCase):
    def setUp(self):
        import tempfile
        from unittest.mock import patch

        module = runpy.run_path(str(Path(__file__).with_name('rusti-updates')))
        self.assertIn('check', module)
        self.check = module['check']
        self.main = module['main']
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name)
        env = patch.dict('os.environ', HOME=tmp.name, CHECKUPDATES_DB='/wrong',
                         BASH_ENV='untrusted', PATH='/untrusted')
        env.start()
        self.addCleanup(env.stop)
        runner = patch('subprocess.run')
        self.run_check = runner.start()
        self.addCleanup(runner.stop)

    def aur(self, repo, aur):
        from subprocess import CompletedProcess
        from unittest.mock import patch

        self.run_check.reset_mock()
        self.run_check.side_effect = [CompletedProcess([], *repo),
                                      aur if isinstance(aur, Exception) else CompletedProcess([], *aur)]
        with patch('builtins.print') as output:
            self.main(['--once', '--aur'])
        return json.loads(output.call_args.args[0])

    def test_aur_only_and_clean_zero(self):
        data = self.aur((2, b''), (0, b'foo 1 -> 2 [3h2m]\nbar 3 -> 4\n', b''))
        self.assertEqual(data['text'], '2')
        self.assertIn('2 AUR', data['panel']['subtitle'])
        self.assertEqual(data['panel']['sections'][0], {'title': 'AUR/foo', 'summary': '1 → 2'})
        args, kwargs = self.run_check.call_args
        self.assertEqual(args[0], ['/usr/bin/yay', '-Qua', '--color', 'never'])
        self.assertLessEqual(kwargs['timeout'], 12)
        self.assertNotIn('BASH_ENV', kwargs['env'])
        self.assertEqual(self.aur((2, b''), (1, b'', b''))['text'], '0')

    def test_partial_never_hides_failure_or_reports_zero(self):
        import subprocess
        for failure in [(1, b'', b'private'), (0, b'private', b''), (0, b'', b''),
                        (0, b'x 1 -> 2\n', b'private'), FileNotFoundError(),
                        subprocess.TimeoutExpired('yay', 12)]:
            self.assertEqual(self.aur((2, b''), failure)['text'], '?')
            data = self.aur((0, b'pkg 1 -> 2\n'), failure)
            self.assertEqual(data['text'], '1')
            self.assertIn('AUR unavailable', data['panel']['subtitle'])
            self.assertNotIn('private', json.dumps(data))
        data = self.aur((1, b''), (0, b'foo 1 -> 2\n', b''))
        self.assertIn('Repos unavailable', data['tooltip'])
        self.assertEqual(data['text'], '1')

    def test_mixed_preview_includes_both_and_deduplicates_before_truncation(self):
        rows = [f"pkg{i}{'a'*80} {'1'*100} -> {'2'*100}\n" for i in range(120)]
        data = self.aur((0, ''.join(rows).encode()), (0, (rows[-1] + 'foreign 1 -> 2 [12d8h]\n').encode(), b''))
        self.assertIn('120 repo', data['tooltip'])
        self.assertIn('1 AUR', data['tooltip'])
        self.assertEqual(len(data['panel']['sections']), 16)
        self.assertIn('AUR/foreign', str(data['panel']['sections']))
        self.assertLessEqual(len(json.dumps(data)) + 1, 8192)

    def test_stream_and_single_check(self):
        from unittest.mock import patch

        self.assertTrue(callable(self.main))
        for code, text, delay in [(2, '0', 3600), (1, '?', 900)]:
            self.run_check.return_value.returncode = code
            self.run_check.return_value.stdout = b''
            with (patch('builtins.print') as output,
                  patch('time.sleep', side_effect=AssertionError('sleep ignores suspend')),
                  patch('os.timerfd_create', wraps=os.timerfd_create) as timer,
                  patch('os.timerfd_settime', side_effect=StopIteration) as arm):
                self.main(['--once'])
                timer.assert_not_called()
                self.assertEqual(json.loads(output.call_args.args[0])['text'], text)
                with self.assertRaises(StopIteration):
                    self.main([])
                timer.assert_called_once_with(time.CLOCK_BOOTTIME)
                self.assertEqual(arm.call_args.kwargs['initial'], delay)
                with self.assertRaises(OSError):
                    os.fstat(arm.call_args.args[0])
                self.assertTrue(output.call_args.kwargs['flush'])

    def test_isolated_sync(self):
        self.run_check.return_value.returncode = 0
        self.run_check.return_value.stdout = b'pkg 1 -> 2\n'
        self.assertEqual(self.check()['text'], '1')
        args, kwargs = self.run_check.call_args
        self.assertEqual(args[0][-2:], ['/usr/bin/checkupdates', '--nocolor'])
        self.assertIn('/usr/bin/timeout', args[0])
        self.assertEqual(args[0][:3], ['/usr/bin/flock', '-w', '70'])
        env = kwargs['env']
        self.assertEqual(env['PATH'], '/usr/bin')
        self.assertNotIn('BASH_ENV', env)
        db = self.home / '.cache/rusti-updates'
        self.assertEqual(env['CHECKUPDATES_DB'], str(db))
        self.assertEqual(db.stat().st_mode & 0o777, 0o700)

    def test_unavailable_on_missing_command(self):
        self.run_check.side_effect = FileNotFoundError()
        self.assertEqual(self.check()['text'], '?')

    def test_refuse_redirected_cache(self):
        (self.home / '.cache').mkdir()
        (self.home / '.cache/rusti-updates').symlink_to(self.home)
        self.assertEqual(self.check()['text'], '?')
        self.run_check.assert_not_called()


if __name__ == '__main__':
    unittest.main()
