"""Small, durable phase events independent of the gate's large result snapshot."""
import contextlib
import contextvars
import datetime
import functools
import inspect
import itertools
import json
import os
import threading
import time


class PhaseTimings:
    def __init__(self, path):
        self.path = path
        self.path.touch(exist_ok=False)
        self.lock = threading.Lock()
        self.ids = itertools.count(1)
        self.current = contextvars.ContextVar('gate_phase', default=None)

    def emit(self, event):
        event['utc'] = datetime.datetime.now(datetime.timezone.utc).isoformat()
        with self.lock, self.path.open('a', encoding='utf-8') as stream:
            stream.write(json.dumps(event, separators=(',', ':')) + '\n')
            stream.flush()
            os.fsync(stream.fileno())

    @contextlib.contextmanager
    def phase(self, name, **context):
        with self.lock:
            identity = next(self.ids)
        parent = self.current.get()
        self.emit(dict(event='start', id=identity, parent_id=parent, phase=name, **context))
        token = self.current.set(identity)
        began = time.monotonic()
        outcome = dict(status='ok')
        try:
            yield
        except BaseException as error:
            outcome = dict(status='error', error_type=type(error).__name__)
            raise
        finally:
            try:
                self.emit(dict(event='end', id=identity, parent_id=parent, phase=name,
                               elapsed_seconds=time.monotonic() - began, **outcome, **context))
            finally:
                self.current.reset(token)

    def exit_stack(self):
        timings = self

        class TimedExitStack(contextlib.ExitStack):
            def __exit__(self, *error):
                with timings.phase('fixture contexts shutdown'):
                    return super().__exit__(*error)
        return TimedExitStack()

    def track(self, function):
        signature = inspect.signature(function)

        @functools.wraps(function)
        def measured(*args, **kwargs):
            arguments = signature.bind(*args, **kwargs).arguments
            # Fixed bounded identifiers only: never persist requests or credentials.
            context = {key: arguments[key] for key in ('label', 'mode', 'number', 'seconds')
                       if key in arguments and isinstance(arguments[key], (str, int, float))}
            if 'e' in arguments:
                context['engine'] = arguments['e'].folder.name
            with self.phase(function.__name__, **context):
                return function(*args, **kwargs)
        return measured
