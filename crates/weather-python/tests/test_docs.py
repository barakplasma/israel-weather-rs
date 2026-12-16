import inspect

import israel_weather
from israel_weather import Client, WeatherIL, WeatherUnavailableError


def public_methods(cls):
    return [
        name
        for name, member in inspect.getmembers(cls, callable)
        if not name.startswith("_")
    ]


def test_public_api_has_docstrings():
    for obj in (israel_weather, Client, WeatherIL, WeatherUnavailableError):
        assert inspect.getdoc(obj), obj
    for cls in (Client, WeatherIL):
        for name in public_methods(cls):
            assert inspect.getdoc(getattr(cls, name)), f"{cls.__name__}.{name}"
