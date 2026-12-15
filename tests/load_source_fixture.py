"""Load a test subject by filename without putting its directory on sys.path."""
import importlib.util
import sys


def load_source(path, name, *, register=False):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    if register:
        sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module
