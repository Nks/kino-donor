#!/usr/bin/env python3
"""Generate differential vectors by calling the donor Python implementation."""
from __future__ import annotations

import base64
import fnmatch as py_fnmatch
import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
from types import SimpleNamespace
from unittest.mock import patch


HERE = Path(__file__).resolve().parent
OUT_DIR = Path(os.environ.get("KINO_VECTOR_OUT", str(HERE)))
WORK = tempfile.TemporaryDirectory(prefix="kino-donor-vectors-")
WORK_PATH = Path(WORK.name)

if len(sys.argv) < 2:
    raise SystemExit("usage: generate.py /path/to/donor_agent.py")

# Keep import-time configuration independent of the host running the generator.
for _name in (
    "DONOR_TOKEN_FILE",
    "DONOR_TOKEN",
    "EXCLUDE_DIRS",
    "PLEX_DB",
    "JELLYFIN_DB",
    "PROBE_CACHE",
    "ALLOWLIST_CACHE",
    "HUB_URL",
    "ALLOW_INSECURE_HTTP",
    "PLEDGED_MBPS",
    "RATE_LIMIT_MBPS",
    "MAX_MBPS",
    "RATE_LIMIT_ENABLED",
    "MOVIES_DIR",
    "TV_DIR",
):
    os.environ.pop(_name, None)
os.environ["DONOR_TOKEN"] = ""
os.environ["EXCLUDE_DIRS"] = ""
os.environ["PROBE_CACHE"] = str(WORK_PATH / "probe-cache.json")
os.environ["ALLOWLIST_CACHE"] = str(WORK_PATH / "allowlist.json")
os.environ["HUB_URL"] = "https://example.invalid"
os.environ["HOME"] = str(WORK_PATH)
os.environ["MOVIES_DIR"] = str(WORK_PATH / "movies")
os.environ["TV_DIR"] = str(WORK_PATH / "tv")

_spec = importlib.util.spec_from_file_location("kino_donor_vectors_donor", Path(sys.argv[1]).resolve())
if _spec is None or _spec.loader is None:
    raise RuntimeError(f"cannot load donor agent: {sys.argv[1]}")
agent = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = agent
_spec.loader.exec_module(agent)


def _case(input_value, function):
    return {"in": input_value, "out": function()}


def _write_vectors(name, cases):
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    lines = ["["]
    for index, item in enumerate(cases):
        encoded = json.dumps(
            item,
            ensure_ascii=False,
            sort_keys=True,
            separators=(",", ":"),
            allow_nan=False,
        )
        lines.append(encoded + ("," if index + 1 < len(cases) else ""))
    lines.append("]")
    with (OUT_DIR / f"{name}.json").open("w", encoding="utf-8", newline="\n") as handle:
        handle.write("\n".join(lines) + "\n")


def build_fnmatch():
    pairs = [
        ("", ""),
        ("", "*"),
        ("", "?"),
        ("", "[*]"),
        ("abc", "*"),
        ("abc", "?"),
        ("abc", "a?c"),
        ("abc", "a*c"),
        ("a/b", "*"),
        ("a/b", "a?b"),
        ("a\nb", "*"),
        ("a\nb", "a?b"),
        ("foo/bar", "foo/*"),
        ("foo/bar", "foo?bar"),
        ("foo\nbar", "foo*bar"),
        ("abc", "a[ab]c"),
        ("abc", "a[!x]c"),
        ("abc", "a[^x]c"),
        ("b", "[a-c]"),
        ("d", "[a-c]"),
        ("c", "[c-a]"),
        ("-", "[c-a]"),
        ("]", "[]]"),
        ("]", "[]"),
        ("[", "["),
        ("[", "[abc"),
        ("a[b", "a[b"),
        ("a", "[a-z]"),
        ("A", "[a-z]"),
        ("İ", "[i]"),
        ("İ", "i"),
        ("ß", "[s]"),
        ("ß", "ss"),
        ("Σ", "[σ]"),
        ("Σ", "σ"),
        ("σ", "[Σ]"),
        ("Ж", "[ж]"),
        ("ж", "[Ж]"),
        (" ", "*"),
        (" ", "?"),
        ("a b", "a?b"),
        ("a b", "a*b"),
        ("abc", ""),
        ("", "abc"),
        ("a/b", "a[b"),
        ("a\nb", "a[b"),
        ("ж", "?"),
        ("ж", "[ж]"),
        ("ж", "[а-я]"),
        ("Ж", "[а-я]"),
        ("a\\b", "a\\b"),
        ("a\\b", "a?b"),
        ("ab", "a\\b"),
    ]
    return [
        _case(
            {"name": name, "pattern": pattern},
            lambda name=name, pattern=pattern: py_fnmatch.fnmatchcase(name, pattern),
        )
        for name, pattern in pairs
    ]


def _exclude_case(raw, parts, is_dir=False):
    input_value = {"raw": raw, "parts": list(parts), "is_dir": is_dir}

    def run():
        patterns = agent.parse_exclude_patterns(raw)
        return {
            "patterns": patterns,
            "excluded": agent.is_rel_excluded(tuple(parts), patterns, is_dir=is_dir),
        }

    return _case(input_value, run)


_EXCLUSION_CASES = [
    ("/a*", ("a", "b", "file"), False),
    ("/a*", ("b", "a", "file"), False),
    ("*.mkv", ("nested", "movie.mkv"), False),
    ("*.mkv", ("nested", "movie.txt"), False),
    ("/a?b/file", ("aXb", "file"), False),
    ("/a?b/file", ("x", "aXb", "file"), False),
    ("a?b", ("x", "aXb", "file"), False),
    ("/[ab]oo/file", ("boo", "file"), False),
    ("/[ab]oo/file", ("x", "boo", "file"), False),
    ("[ab]oo", ("x", "boo", "file"), False),
    ("[ab]oo", ("x", "coo", "file"), False),
    ("foo/", ("foo",), False),
    ("foo/", ("a", "foo"), False),
    ("foo/bar/", ("foo", "bar"), False),
    ("/a*file", ("a", "b", "file"), False),
    ("a/*.mkv", ("a", "b", "x.mkv"), False),
    ("a/*.mkv", ("a", "b", "file"), False),
]


def build_exclude():
    cases = [
        ("", (), False),
        (" ", ("foo",), False),
        ("# comment", ("foo",), False),
        ("foo,bar;baz\nqux", ("foo", "file"), False),
        (" Foo / Bar/ ", ("foo", "bar", "file"), False),
        ("/rooted/", ("rooted", "file"), False),
        ("/rooted/", ("a", "rooted", "file"), False),
        ("foo/", ("foo", "file"), False),
        ("foo/", ("foo",), True),
        ("foo/", ("a", "foo", "file"), False),
        ("foo/bar", ("foo", "bar", "file"), False),
        ("foo/bar", ("a", "foo", "bar", "file"), False),
        ("foo\\bar", ("foo", "bar", "file"), False),
        ("foo,, ; #x\n BAR ", ("bar", "file"), False),
        ("FOO", ("foo", "file"), False),
        ("İ", ("i", "file"), False),
        ("İ", ("İ", "file"), False),
        ("ß", ("ss", "file"), False),
        ("ß", ("ß", "file"), False),
        ("Σ", ("σ", "file"), False),
        ("Σ", ("Σ", "file"), False),
        ("foo", ("foo",), True),
        ("foo", ("foo", "bar"), True),
        ("foo", ("foo", "bar"), False),
        ("foo/", ("foo", "bar"), True),
        ("foo/", ("foo", "bar"), False),
        ("/foo", ("foo", "bar"), False),
        ("/foo", ("a", "foo", "bar"), False),
        ("foo/bar/", ("foo", "bar", "baz"), True),
        ("foo/bar/", ("foo", "bar", "baz"), False),
        ("foo/bar/", ("a", "foo", "bar", "baz"), False),
        ("foo, /bar/", ("bar", "baz"), False),
        ("", ("foo",), False),
    ]
    cases.extend(_EXCLUSION_CASES)
    return [_exclude_case(raw, parts, is_dir) for raw, parts, is_dir in cases]


def _kino_case(path, is_dir, files, env_patterns=None):
    patterns = list(env_patterns or [])
    setup = [
        {"path": file_path, "data_b64": base64.b64encode(data).decode("ascii")}
        for file_path, data in files
    ]
    input_value = {
        "path": path,
        "is_dir": is_dir,
        "setup": {"files": setup},
        "env_patterns": patterns,
    }

    def run():
        with tempfile.TemporaryDirectory(prefix="kino-case-", dir=WORK_PATH) as temp:
            root = Path(temp) / "root"
            root.mkdir()
            for item in setup:
                file_path = root / item["path"]
                file_path.parent.mkdir(parents=True, exist_ok=True)
                file_path.write_bytes(base64.b64decode(item["data_b64"]))
            target = root / path
            if is_dir:
                target.mkdir(parents=True, exist_ok=True)
            else:
                target.parent.mkdir(parents=True, exist_ok=True)
                if not target.exists():
                    target.write_bytes(b"x")
            agent.clear_kinoignore_cache()
            return agent.is_target_excluded(
                target,
                root,
                env_patterns=list(patterns),
                is_dir=is_dir,
            )

    return _case(input_value, run)


def build_kinoignore():
    cases = [
        _kino_case("movie.mkv", False, [(".kinoignore", b"")]),
        _kino_case("movie.mkv", False, [(".kinoignore", b"*")]),
        _kino_case("movie.mkv", False, [(".kinoignore", b"# comment\n\n")]),
        _kino_case("foo/movie.mkv", False, [(".kinoignore", b"foo\r\n")]),
        _kino_case("bar/movie.mkv", False, [(".kinoignore", b"foo\r\n")]),
        _kino_case("movie.mkv", False, [(".kinoignore", b"\xff")]),
        _kino_case("foo/movie.mkv", False, [(".kinoignore", b"\xff\nfoo\n")]),
        _kino_case("movie.mkv", False, [(".kinoignore", b"\xff\n*\n")]),
        _kino_case("nested/movie.mkv", False, [("nested/.kinoignore", b"")]),
        _kino_case("nested/movie.mkv", False, [("nested/.kinoignore", b"*")]),
        _kino_case("nested/movie.mkv", False, [("nested/.kinoignore", b"# comment\n")]),
        _kino_case("nested/foo/movie.mkv", False, [("nested/.kinoignore", b"foo\r\n")]),
        _kino_case("nested/bar/movie.mkv", False, [("nested/.kinoignore", b"foo\r\n")]),
        _kino_case("nested/foo/movie.mkv", False, [("nested/.kinoignore", b"\xff\nfoo\n")]),
        _kino_case("nested/movie.mkv", False, [("nested/.kinoignore", b"\xff")]),
        _kino_case("nested/foo", True, [("nested/.kinoignore", b"foo/")]),
        _kino_case("nested/foo/movie.mkv", False, [("nested/.kinoignore", b"foo/")]),
        _kino_case("nested/bar/movie.mkv", False, [("nested/.kinoignore", b"foo/")]),
        _kino_case("nested/foo/movie.mkv", False, [("nested/.kinoignore", b"/foo")]),
        _kino_case("nested/bar/foo/movie.mkv", False, [("nested/.kinoignore", b"/foo")]),
        _kino_case("nested/foo/bar/movie.mkv", False, [("nested/.kinoignore", b"foo/bar")]),
        _kino_case("nested/local/movie.mkv", False, [(".kinoignore", b"rootonly"), ("nested/.kinoignore", b"local")]),
        _kino_case("nested/rootonly/movie.mkv", False, [(".kinoignore", b"rootonly"), ("nested/.kinoignore", b"local")]),
        _kino_case("other/local/movie.mkv", False, [("nested/.kinoignore", b"local")]),
        _kino_case("nested", True, [("nested/.kinoignore", b"")]),
        _kino_case("movie", True, [(".kinoignore", b"")]),
        _kino_case("foo", True, [(".kinoignore", b"*")]),
        _kino_case("movie.mkv", False, [(".kinoignore", b"# comment\r\n\r\n")]),
        _kino_case("movie.mkv", False, [(".kinoignore", b" \r\n\t")]),
        _kino_case("nested/foo/bar/movie.mkv", False, [("nested/.kinoignore", b"foo\\bar")]),
        _kino_case("env/movie.mkv", False, [(".kinoignore", b"local")], ["env"]),
        _kino_case("foo/movie.mkv", False, [], ["foo/"]),
        _kino_case("nested/foo/movie.mkv", False, [(".kinoignore", b""), ("nested/.kinoignore", b"foo")]),
        _kino_case("nested/movie.mkv", False, [(".kinoignore", b"*"), ("nested/.kinoignore", b"# comment")]),
    ]
    for raw, parts, is_dir in _EXCLUSION_CASES:
        path = "/".join(parts)
        cases.append(_kino_case(path, is_dir, [(".kinoignore", (raw + "\n").encode("utf-8"))]))
        cases.append(_kino_case(path, is_dir, [], agent.parse_exclude_patterns(raw)))
    return cases


def _junk_case(parts, is_dir=False, file_size=None):
    return _case(
        {"parts": list(parts), "is_dir": is_dir, "file_size": file_size},
        lambda: agent._is_junk_path(tuple(parts), is_dir=is_dir, file_size=file_size),
    )


def build_junk():
    threshold = 100 * 1024 * 1024
    cases = [
        (("movie.mkv",), False, None),
        (("", "movie.mkv"), False, None),
        ((".hidden", "movie.mkv"), False, None),
        (("..", "movie.mkv"), False, None),
        (("@eaDir", "movie.mkv"), False, None),
        (("#Recycle", "movie.mkv"), False, None),
        (("$Recycle.Bin", "movie.mkv"), False, None),
        (("System Volume Information", "movie.mkv"), False, None),
        (("Extras", "movie.mkv"), False, None),
        (("Featurettes", "movie.mkv"), False, None),
        (("Trailers", "movie.mkv"), False, None),
        (("Samples", "movie.mkv"), False, None),
        (("sample", "movie.mkv"), True, None),
        (("sample.mkv",), False, None),
        (("SAMPLE.MKV",), False, None),
        (("movie.sample.mkv",), False, None),
        (("movie-sample.mkv",), False, None),
        (("movie sample.mkv",), False, None),
        (("movie_sample.mkv",), False, None),
        (("movie.sample",), False, None),
        (("movie.sample.foo",), False, threshold - 1),
        (("movie.sample.foo",), False, threshold),
        (("movie.sample.foo",), False, None),
        (("movie.sample.foo",), True, threshold - 1),
        (("movie.sample.foo.bar",), False, threshold - 1),
        (("movie.sample.foo.bar",), False, threshold),
        (("movie.sample.foo.bar",), False, threshold + 1),
        (("movie.sample.foo.bar",), False, None),
        (("movie.sample.foo.bar",), True, threshold - 1),
        (("movie.sample.foo.bar",), False, 0),
        (("movie.samples.foo",), False, threshold - 1),
        (("movie.samples.foo",), False, threshold),
        (("sample.foo",), False, threshold),
        (("sample.foo",), True, threshold - 1),
        (("movie", "sample.mkv"), False, threshold + 1),
        (("movie", "sample.mkv"), True, threshold - 1),
        (("İ", "movie.mkv"), False, None),
        (("ß", "movie.mkv"), False, None),
        (("Σ", "movie.mkv"), False, None),
        (("movie", "SamplE"), False, threshold - 1),
        (("movie", "SamplE"), False, threshold),
    ]
    return [_junk_case(parts, is_dir, size) for parts, is_dir, size in cases]


def _lang_case(label, fallback=""):
    return _case(
        {"label": label, "fallback_lang": fallback},
        lambda: agent._guess_sub_lang_and_flags(label, fallback),
    )


def build_lang():
    cases = [
        ("", ""),
        (" ", ""),
        (None, ""),
        ("рус", ""),
        ("РУС", ""),
        ("англ", ""),
        ("АНГЛ", ""),
        ("русский", ""),
        (" Russian ", ""),
        ("English", ""),
        ("Ukrainian", ""),
        ("рус forced", ""),
        ("Форс", ""),
        ("ФОРС", ""),
        ("НАДПИСИ", ""),
        ("Signs", ""),
        ("forced", ""),
        ("forced_subs", ""),
        ("notforced", ""),
        ("pre-forced-post", ""),
        ("forced2", ""),
        ("2forced", ""),
        ("forced!", ""),
        ("movie.ru.forced", ""),
        ("movie.eng signs", ""),
        ("İ", ""),
        ("ß", ""),
        ("Σ", ""),
        ("Σ forced", ""),
        ("movie", "rus"),
        ("movie", " ENG "),
        ("movie", "xx"),
        ("movie", "İ"),
        (" movie english ", ""),
        ("movie.рус", ""),
        ("movie.англ forced", ""),
        ("movie.ja", ""),
        ("movie.zho", ""),
        ("movie.forced", "fr"),
        ("movie", "fr"),
        ("movie", "FR"),
        ("", "ru"),
        (" ", "eng"),
        (" forced ", "rus"),
        ("movie.ru.eng", ""),
        ("movie.eng", "ru"),
        ("movie.ru", "eng"),
    ]
    return [_lang_case(label, fallback) for label, fallback in cases]


def _guid_case(text):
    def run():
        return {
            "all": agent._parse_guid_ids(text),
            "urls_only": agent._parse_provider_urls_only(text),
        }

    return _case({"text": text}, run)


def build_guid():
    texts = [
        "",
        " ",
        None,
        "imdb://tt1234567",
        "IMDB://TT1234567",
        "imdb://1234567",
        "com.plexapp.agents.imdb://tt7654321",
        "https://www.imdb.com/title/tt1234567/",
        "http://imdb.com/title/1234567/",
        "imdb.com/title/tt1234567",
        "https://imdb.com/title/tt1234567/",
        "tt1234567",
        "free text tt1234567 here",
        "tt12345",
        "tt123456789",
        "imdb://tt12345",
        "imdb://tt1234567extra",
        "tmdb://123",
        "com.plexapp.agents.themoviedb://123",
        "https://www.themoviedb.org/movie/123",
        "http://themoviedb.org/tv/123",
        "themoviedb.org/movie/123",
        "tmdb://1234567890",
        "tmdb://12345678901",
        "tvdb://456",
        "com.plexapp.agents.thetvdb://456",
        "https://www.thetvdb.com/series/foo?id=456",
        "http://thetvdb.com/?id=456",
        "thetvdb.com/?id=456",
        "imdb://tt1234567 tmdb://123 tvdb://456",
        "https://imdb.com/title/tt1234567/ https://themoviedb.org/movie/123 https://thetvdb.com/?id=456",
        "imdb://tt1234567 imdb://tt7654321",
        "https://imdb.com/title/tt1234567/ imdb://tt7654321",
        "imdb://tt1234567\n tmdb://123",
        " https://www.imdb.com/title/tt1234567/ \t",
        "https://www.imdb.com/title/tt1234567",
        "https://www.imdb.com/title/tt1234567?x=1",
        "https://www.imdb.com/title/tt1234567extra",
        "https://www.themoviedb.org/movie/123abc",
        "https://www.thetvdb.com/series/foo?id=456&lang=en",
        "https://www.thetvdb.com/series/foo?id=456\nhttps://imdb.com/title/tt1234567/",
        "https://www.imdb.com/title/tt1234567/\nhttps://www.imdb.com/title/tt7654321/",
        "https://www.imdb.com/title/tt1234567/ https://www.imdb.com/title/1234567/",
    ]
    return [_guid_case(text) for text in texts]


def _nfo_case(text=None, data=None, size=None):
    if data is None:
        input_value = {"text": "" if text is None else text}
    else:
        input_value = {"bytes_b64": base64.b64encode(data).decode("ascii")}
    if size is not None:
        input_value["size"] = size

    def run():
        with tempfile.TemporaryDirectory(prefix="nfo-case-", dir=WORK_PATH) as temp:
            nfo = Path(temp) / "movie.nfo"
            if "bytes_b64" in input_value:
                raw = base64.b64decode(input_value["bytes_b64"])
            else:
                raw = input_value["text"].encode("utf-8")
            if size is not None:
                if len(raw) > size:
                    raise ValueError("NFO fixture is larger than its requested size")
                raw += b" " * (size - len(raw))
            nfo.write_bytes(raw)
            agent.clear_nfo_cache()
            return agent._parse_single_nfo(nfo)

    return _case(input_value, run)


def build_nfo():
    exact_size = 256 * 1024
    return [
        _nfo_case(""),
        _nfo_case("   \n\t"),
        _nfo_case("<movie><imdbid>tt1234567</imdbid></movie>"),
        _nfo_case('<imdbid attr="x"> TT1234567 </imdbid>'),
        _nfo_case("<tmdbid>123</tmdbid>"),
        _nfo_case("<tvdbid>456</tvdbid>"),
        _nfo_case("<imdbid>1234567</imdbid>"),
        _nfo_case("<imdbid>tt12345</imdbid>"),
        _nfo_case('<uniqueid type="imdb">tt1234567</uniqueid>'),
        _nfo_case("<uniqueid type='tmdb'>123</uniqueid>"),
        _nfo_case('<uniqueid type="TVDB" default="true">456</uniqueid>'),
        _nfo_case('<uniqueid type="imdb">tt1234567</uniqueid><uniqueid type="imdb">tt7654321</uniqueid>'),
        _nfo_case("<id>tt1234567</id>"),
        _nfo_case("<guid>imdb://tt1234567</guid>"),
        _nfo_case("<url>https://www.imdb.com/title/tt1234567/</url>"),
        _nfo_case("<url>tmdb://123</url>"),
        _nfo_case("<url>tvdb://456</url>"),
        _nfo_case("https://www.imdb.com/title/tt1234567/\nhttps://themoviedb.org/movie/123"),
        _nfo_case("<plot>https://www.imdb.com/title/tt1234567/</plot>"),
        _nfo_case("<outline>tmdb://123</outline>"),
        _nfo_case("<description>https://www.imdb.com/title/tt1234567/</description>"),
        _nfo_case("<plot><![CDATA[https://www.imdb.com/title/tt1234567/]]></plot>"),
        _nfo_case("<![CDATA[https://www.imdb.com/title/tt1234567/]]>"),
        _nfo_case("<title>https://www.imdb.com/title/tt1234567/</title>"),
        _nfo_case("<tag>tmdb://123</tag>"),
        _nfo_case('<imdbid>tt1234567</imdbid><uniqueid type="imdb">tt7654321</uniqueid>'),
        _nfo_case('<id>tt1234567</id><guid>imdb://tt7654321</guid>'),
        _nfo_case('<imdbid>tt1234567</imdbid><url>https://imdb.com/title/tt7654321/</url>'),
        _nfo_case('<uniqueid type="tmdb">123</uniqueid><url>https://themoviedb.org/movie/456</url>'),
        _nfo_case("<imdbid>tt1234567</imdbid><tmdbid>123</tmdbid><tvdbid>456</tvdbid>"),
        _nfo_case("<imdbid>tt1234567</imdbid></tmdbid>"),
        _nfo_case('<uniqueid type="imdb">  tt1234567  </uniqueid>'),
        _nfo_case("tt1234567"),
        _nfo_case("https://imdb.com/title/1234567/"),
        _nfo_case("<imdbid>tt1234567</imdbid>", size=exact_size),
        _nfo_case("<imdbid>tt1234567</imdbid>", size=exact_size + 1),
        _nfo_case(data=b"\xff<imdbid>tt1234567</imdbid>"),
        _nfo_case("<plot>\nhttps://www.imdb.com/title/tt1234567/\n</plot>"),
        _nfo_case("<url><![CDATA[https://www.imdb.com/title/tt1234567/]]></url>"),
    ]


def _merge_case(sources):
    return _case({"sources": sources}, lambda: agent._merge_provider_ids(sources))


def build_merge():
    sources = [
        [],
        [{}],
        [None],
        [{"imdb": "tt1234567"}],
        [{"tmdb": "123"}],
        [{"tvdb": "456"}],
        [{"imdb": "tt1234567"}, {"tmdb": "123"}],
        [{"imdb": "tt1234567", "tmdb": "123"}, {"tvdb": "456"}],
        [{"imdb": "tt1234567"}, {"imdb": "tt7654321"}],
        [{"imdb": "tt1234567"}, {"imdb": "tt7654321", "tmdb": "123"}],
        [{"imdb": "tt1234567", "tmdb": "123"}, {"imdb": "tt1234567", "tmdb": "123"}],
        [{"imdb": "tt1234567"}, {"imdb": "tt1234567"}],
        [{"imdb": "tt1234567"}, {"imdb": "TT1234567"}],
        [{"imdb": "tt1234567"}, {"imdb": " tt1234567 "}],
        [{"imdb": ""}, {"tmdb": "123"}],
        [{"imdb": "tt1234567", "tmdb": ""}, {"tmdb": "123"}],
        [{"imdb": "tt1234567", "tmdb": "123"}, {"imdb": "tt1234567", "tmdb": "456"}, {"tvdb": "456"}],
        [{"imdb": "tt1234567"}, {"tmdb": "123"}, {"imdb": "tt7654321"}],
        [{"imdb": "tt1234567"}, None, {"tmdb": "123"}],
        [{"imdb": "tt1234567"}, {"imdb": "tt1234567", "tmdb": ""}, {"tmdb": "123"}],
        [{"imdb": "tt1234567", "tmdb": "123"}, {"imdb": "tt7654321", "tmdb": "123"}, {"tvdb": "456"}],
    ]
    return [_merge_case(items) for items in sources]


def _apply_index_op(store, operation):
    triple, pair, base = agent._path_suffix_keys(operation["path"])
    levels = {"triple": triple, "pair": pair, "base": base}
    key = operation["key"] if "key" in operation else levels[operation["level"]]
    agent._add_unique_index_entry(
        store,
        key,
        operation["pids"],
        strict_single=operation.get("strict_single", False),
        file_size=operation.get("file_size"),
    )


def _lookup_case(path_ops, base_ops, path, size=None):
    input_value = {
        "path_ops": path_ops,
        "base_ops": base_ops,
        "lookup": {"path": path, "file_size": size},
    }

    def run():
        raw_path = {}
        raw_base = {}
        for operation in path_ops:
            _apply_index_op(raw_path, operation)
        for operation in base_ops:
            _apply_index_op(raw_base, operation)
        by_path = agent._finalize_unique_index(raw_path)
        by_base = agent._finalize_unique_index(raw_base)
        result = agent._lookup_provider_index(
            path,
            by_path,
            by_base,
            file_size=size,
        )
        return {"by_path": by_path, "by_base": by_base, "lookup": result}

    return _case(input_value, run)


def _op(path, level, pids, size=None, strict=False):
    operation = {"path": path, "level": level, "pids": pids, "strict_single": strict}
    if size is not None:
        operation["file_size"] = size
    return operation


def build_lookup():
    imdb = {"imdb": "tt1234567"}
    other_imdb = {"imdb": "tt7654321"}
    tmdb = {"tmdb": "123"}
    tvdb = {"tvdb": "456"}
    return [
        _lookup_case([], [], "season/episode/movie.mkv", 100),
        _lookup_case([_op("season/episode/movie.mkv", "triple", imdb, 100)], [], "season/episode/movie.mkv", 100),
        _lookup_case([_op("season/episode/movie.mkv", "triple", imdb, 100)], [], "season/episode/movie.mkv", 999),
        _lookup_case([_op("season/episode/movie.mkv", "pair", tmdb, 100)], [], "other/episode/movie.mkv", 100),
        _lookup_case([_op("season/episode/movie.mkv", "pair", tmdb, 100)], [], "other/episode/movie.mkv", 999),
        _lookup_case([], [_op("season/episode/movie.mkv", "base", tvdb, 100, True)], "other/other/movie.mkv", 100),
        _lookup_case([], [_op("season/episode/movie.mkv", "base", tvdb, 100, True)], "other/other/movie.mkv", 999),
        _lookup_case([_op("season/episode/movie.mkv", "pair", tmdb)], [], "other/episode/movie.mkv"),
        _lookup_case([_op("season/episode/movie.mkv", "pair", tmdb, 100)], [], "other/episode/movie.mkv"),
        _lookup_case([_op("season/episode/movie.mkv", "pair", tmdb, 100)], [], "other/episode/movie.mkv", 0),
        _lookup_case([_op("season/episode/movie.mkv", "pair", imdb, 100), _op("season/episode/movie.mkv", "pair", imdb, 100)], [], "other/episode/movie.mkv", 100),
        _lookup_case([_op("season/episode/movie.mkv", "pair", imdb, 100), _op("season/episode/movie.mkv", "pair", imdb, 200)], [], "other/episode/movie.mkv", 100),
        _lookup_case([_op("season/episode/movie.mkv", "pair", imdb, 100), _op("season/episode/movie.mkv", "pair", other_imdb, 100)], [], "other/episode/movie.mkv", 100),
        _lookup_case([], [_op("season/episode/movie.mkv", "base", imdb, 100, True), _op("season/episode/movie.mkv", "base", imdb, 100, True)], "other/movie.mkv", 100),
        _lookup_case([_op("season/episode/movie.mkv", "triple", imdb, 100, True), _op("season/episode/movie.mkv", "triple", other_imdb, 100, True)], [], "season/episode/movie.mkv", 100),
        _lookup_case([_op("Season/Episode/Movie.MKV", "pair", tmdb, 100)], [], "other/episode/movie.mkv", 100),
        _lookup_case([_op("Season/Straße/Movie.MKV", "pair", tmdb, 100)], [], "other/strasse/movie.mkv", 100),
        _lookup_case([_op("Season/Σ/Movie.MKV", "pair", tmdb, 100)], [], "other/σ/movie.mkv", 100),
        _lookup_case([_op("Season/İ/Movie.MKV", "pair", tmdb, 100)], [], "other/i̇/movie.mkv", 100),
        _lookup_case([_op("Season/İ/Movie.MKV", "pair", tmdb, 100)], [], "other/i/movie.mkv", 100),
        _lookup_case([_op("season/episode/movie.mkv", "triple", imdb, 100), _op("season/episode/movie.mkv", "pair", tmdb, 100)], [], "season/episode/movie.mkv", 100),
        _lookup_case([_op("season/episode/movie.mkv", "pair", tmdb, 100)], [_op("season/episode/movie.mkv", "base", tvdb, 200, True)], "other/episode/movie.mkv", 200),
        _lookup_case([_op("season/episode/movie.mkv", "triple", imdb, 100), _op("season/episode/movie.mkv", "triple", other_imdb, 100), _op("season/episode/movie.mkv", "pair", tmdb, 100)], [], "season/episode/movie.mkv", 100),
        _lookup_case([_op("", "triple", imdb, 100)], [], "", 100),
        _lookup_case([_op("season\\episode\\movie.mkv", "triple", imdb, 100)], [], "season/episode/movie.mkv", 100),
        _lookup_case([_op("/season/episode/movie.mkv", "triple", imdb, 100)], [], "/season/episode/movie.mkv", 100),
    ]


def _mbps_case(raw, default=300.0):
    return _case(
        {"raw": raw, "default": default},
        lambda: agent._parse_mbps_env(raw, default),
    )


def build_mbps():
    cases = [
        (None, 300.0),
        ("", 300.0),
        (" ", 300.0),
        ("0", 300.0),
        ("0.0", 300.0),
        ("300", 300.0),
        ("300.5", 300.0),
        ("300,5", 300.0),
        ("  12.25 Mbps ", 300.0),
        ("12,25mbps", 300.0),
        ("12abc", 300.0),
        ("abc12", 300.0),
        ("1e3", 300.0),
        ("1.2.3", 300.0),
        ("1,2,3", 300.0),
        (".5", 300.0),
        ("1.", 300.0),
        ("-5", 300.0),
        ("+5", 300.0),
        ("NaN", 300.0),
        ("inf", 300.0),
        ("١", 300.0),
        ("１２", 300.0),
        ("\t42\n", 300.0),
        ("0", 0.0),
        ("abc", 12.5),
        ("", 7.0),
        (None, 9.5),
        (" 000.50 ", 300.0),
        ("000", 300.0),
        ("1 2", 300.0),
        ("1\n2", 300.0),
        ("1,", 300.0),
        (".", 300.0),
        ("00,5", 300.0),
        ("999999999999999999999999", 300.0),
    ]
    return [_mbps_case(raw, default) for raw, default in cases]


def _probe_raw(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def _probe_case(raw, now_ts=1000.0):
    input_value = {"raw": raw, "now_ts": now_ts}

    def run():
        stat_result = os.stat_result((0o100644, 1, 1, 1, 0, 0, 1024, 0, 0, 0))

        def fake_run(*args, **kwargs):
            return SimpleNamespace(returncode=0, stdout=raw, stderr="")

        with patch.object(agent.subprocess, "run", fake_run):
            meta, _, _ = agent.probe_video(
                Path("movie.mkv"),
                {},
                stat_result=stat_result,
                now_ts=now_ts,
            )
        return meta

    return _case(input_value, run)


def _resolution_raw(width, height):
    return _probe_raw(
        {
            "format": {"duration": "1"},
            "streams": [{"codec_type": "video", "width": width, "height": height}],
        }
    )


def build_probe():
    cases = [
        _probe_case("{}"),
        _probe_case('{"format": {}, "streams": []}'),
        _probe_case('{"format": {"duration": "12.34"}}'),
        _probe_case('{"format": {"bit_rate": "1000000"}}'),
        _probe_case('{"format": {"bit_rate": "", "duration": ""}, "streams": []}'),
        _probe_case('{"format": null, "streams": [{"codec_type": "video", "width": 640, "height": 480}]}'),
        _probe_case('{"format": {"bit_rate": "N/A", "duration": "12"}}'),
        _probe_case('{"format": {"duration": "N/A"}}'),
        _probe_case('{"format": {"bit_rate": "1000000", "duration": "12"}, "streams": [{"codec_type": "video", "width": "N/A", "height": 720}]}'),
        _probe_case('{"format": {"bit_rate": 0, "duration": 0}, "streams": []}'),
        _probe_case('{"format": {"bit_rate": null, "duration": null}, "streams": []}'),
        _probe_case("[]"),
        _probe_case(""),
        _probe_case("null"),
        _probe_case(_probe_raw({"streams": [{"codec_type": "video", "width": 1920, "height": 1080}]})),
        _probe_case(_probe_raw({"format": {"duration": "1.25"}, "streams": [{"codec_type": "video", "width": 0, "height": 0}]})),
        _probe_case(_probe_raw({"format": {"bit_rate": "2000000", "duration": "10.05"}, "streams": [{"codec_type": "audio", "tags": {"title": "audio"}}, {"codec_type": "video", "width": 640, "height": 480, "tags": {"title": "first"}}, {"codec_type": "video", "width": 1920, "height": 1080, "tags": {"artist": "second"}}]})),
        _probe_case(_probe_raw({"format": {"tags": {"title": "Movie", "TITLE": "Upper", "password": "secret", "comment": "", "artist": 123, "url": "https://example.invalid"}}, "streams": [{"codec_type": "video", "width": 1, "height": 1, "tags": {"handler_name": "handler", "secret": "x", " genre ": "no"}}]})),
        _probe_case(_probe_raw({"format": {"tags": {"title": "x" * 1005}}, "streams": []})),
        _probe_case(_probe_raw({"format": {"tags": {"title": "a" * 990, "artist": "b" * 50}}, "streams": []})),
    ]
    for width, height in (
        (1, 2000),
        (1, 1999),
        (3600, 1),
        (3599, 1),
        (1, 900),
        (1, 899),
        (1700, 1),
        (1699, 1),
        (1, 650),
        (1, 649),
        (1200, 1),
        (1199, 1),
        (1, 400),
        (1, 399),
    ):
        cases.append(_probe_case(_resolution_raw(width, height)))
    cases.append(_probe_case(_probe_raw({"format": {"tags": {"title": "Ж" * 1001}}, "streams": []})))
    return cases


class _FakeSocket:
    def __init__(self):
        self.lines = []
        self.writes = []

    def sendall(self, data):
        raw = bytes(data)
        self.writes.append(raw)
        if not raw.endswith(b"\n"):
            return
        try:
            text = raw.decode("utf-8")
            value = json.loads(text)
        except (UnicodeDecodeError, ValueError):
            return
        if isinstance(value, dict):
            self.lines.append(text[:-1])


class _UnavailableSemaphore:
    def acquire(self, timeout=None):
        return False

    def release(self):
        pass


def _default_reply_setup():
    return {
        "files": [
            {"path": "movies/movie.mkv", "size": 6},
            {"path": "movies/empty.mkv", "size": 0},
            {"path": "movies/sample.mkv", "size": 6},
            {"path": "movies/nested/allowed.mkv", "size": 6},
            {"path": "tv/show.mkv", "size": 6},
        ],
        "dirs": ["movies/nested"],
        "symlinks": [],
        "allowlist": [
            ["movies", "movie.mkv"],
            ["movies", "empty.mkv"],
            ["movies", "sample.mkv"],
            ["movies", "nested/allowed.mkv"],
            ["movies", "missing.mkv"],
            ["tv", "show.mkv"],
            ["tv", "missing.mkv"],
        ],
    }


def _reply_case(command, roots="both", busy=None, setup=None, env_patterns=None):
    if isinstance(command, bytes):
        input_value = {"command_b64": base64.b64encode(command).decode("ascii")}
    elif isinstance(command, str):
        input_value = {"command": command}
    else:
        input_value = {"command_json": command}
    input_value["roots"] = roots
    if busy is not None:
        input_value["busy"] = busy
    input_value["setup"] = _default_reply_setup() if setup is None else setup
    input_value["env_patterns"] = list(env_patterns or [])

    def run():
        with tempfile.TemporaryDirectory(prefix="reply-case-", dir=WORK_PATH) as temp:
            media = Path(temp) / "media"
            movies = media / "movies"
            tv = media / "tv"
            movies.mkdir(parents=True)
            tv.mkdir(parents=True)
            fixture = input_value["setup"]
            for directory in fixture.get("dirs", []):
                (media / directory).mkdir(parents=True, exist_ok=True)
            for item in fixture.get("files", []):
                file_path = media / item["path"]
                file_path.parent.mkdir(parents=True, exist_ok=True)
                if "data_b64" in item:
                    data = base64.b64decode(item["data_b64"])
                    if "size" in item and len(data) != item["size"]:
                        raise ValueError("reply fixture size mismatch")
                    file_path.write_bytes(data)
                else:
                    file_path.write_bytes(b"x" * item["size"])
            for item in fixture.get("symlinks", []):
                link = media / item["path"]
                link.parent.mkdir(parents=True, exist_ok=True)
                link.symlink_to(item["target"])
            if roots == "movies_only":
                media_roots = {"movies": movies}
            elif roots == "tv_only":
                media_roots = {"tv": tv}
            else:
                media_roots = {"movies": movies, "tv": tv}
            agent.set_catalog_allowlist(fixture.get("allowlist", []))
            if "command_b64" in input_value:
                raw_command = base64.b64decode(input_value["command_b64"])
            elif "command" in input_value:
                raw_command = input_value["command"].encode("utf-8")
            else:
                raw_command = json.dumps(
                    input_value["command_json"],
                    ensure_ascii=False,
                    separators=(",", ":"),
                ).encode("utf-8")
            transfer_sem = (
                _UnavailableSemaphore()
                if busy in ("transfer", "both")
                else threading.BoundedSemaphore(1)
            )
            sub_sem = (
                _UnavailableSemaphore()
                if busy in ("sub", "both")
                else threading.BoundedSemaphore(1)
            )
            sock = _FakeSocket()
            agent.clear_kinoignore_cache()
            agent.handle_tunnel_command(
                sock,
                raw_command,
                media_roots=media_roots,
                rate_limiter=agent.TokenBucket(0.0, enabled=False),
                transfer_sem=transfer_sem,
                sub_sem=sub_sem,
                throughput_tracker=agent.ThroughputTracker(),
                env_patterns=list(input_value["env_patterns"]),
                stop_event=threading.Event(),
            )
            return sock.lines

    return _case(input_value, run)


def build_reply():
    not_listed = {
        "files": [{"path": "movies/movie.mkv", "size": 6}],
        "dirs": [],
        "symlinks": [],
        "allowlist": [],
    }
    outside_symlink = {
        "files": [{"path": "outside.mkv", "size": 6}],
        "dirs": [],
        "symlinks": [{"path": "movies/escape.mkv", "target": "../outside.mkv"}],
        "allowlist": [["movies", "escape.mkv"]],
    }
    excluded_symlink = {
        "files": [{"path": "movies/excluded/actual.mkv", "size": 6}],
        "dirs": ["movies/excluded"],
        "symlinks": [{"path": "movies/escape.mkv", "target": "excluded/actual.mkv"}],
        "allowlist": [["movies", "escape.mkv"], ["movies", "excluded/actual.mkv"]],
    }
    return [
        _reply_case(b""),
        _reply_case(b"not json"),
        _reply_case(b"\xff"),
        _reply_case([]),
        _reply_case(None),
        _reply_case("ping"),
        _reply_case(json.dumps("ping")),
        _reply_case({}),
        _reply_case({"op": "unknown"}),
        _reply_case({"op": "ping"}),
        _reply_case({"op": "range"}),
        _reply_case({"op": "range", "kind": " Movies", "path": "movie.mkv"}),
        _reply_case({"op": "range", "kind": "", "path": "movie.mkv"}),
        _reply_case({"op": "range", "kind": None, "path": "movie.mkv"}),
        _reply_case({"op": "range", "kind": True, "path": "movie.mkv"}),
        _reply_case({"op": "range", "kind": "movies"}),
        _reply_case({"op": "range", "kind": "movies", "path": ""}),
        _reply_case({"op": "range", "kind": "movies", "path": " "}),
        _reply_case({"op": "range", "kind": "movies", "path": None}),
        _reply_case({"op": "range", "kind": "movies", "path": 1}),
        _reply_case({"op": "range", "kind": "movies", "path": "bad\x00.mkv"}),
        _reply_case({"op": "range", "kind": "movies", "path": "../outside.mkv"}),
        _reply_case({"op": "range", "kind": "movies", "path": "../../outside.mkv"}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.txt"}),
        _reply_case({"op": "range", "kind": "movies", "path": "sample.mkv"}),
        _reply_case({"op": "range", "kind": "movies", "path": ".hidden.mkv"}),
        _reply_case({"op": "range", "kind": "movies", "path": "missing.mkv"}),
        _reply_case({"op": "range", "kind": "tv", "path": "show.mkv"}, roots="movies_only"),
        _reply_case({"op": "range", "kind": "movies", "path": "empty.mkv", "start": 0, "end": 0}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": -1, "end": 2}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": 0, "end": -1}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": True, "end": 2}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": 0.0, "end": 2}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": "0", "end": 2}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": 6, "end": 6}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": 100, "end": 200}),
        _reply_case({"op": "extract_subs", "kind": "movies", "path": "movie.mkv", "max_bytes": 0}),
        _reply_case({"op": "extract_subs", "kind": "movies", "path": "movie.mkv", "max_bytes": -1}),
        _reply_case({"op": "extract_subs", "kind": "movies", "path": "movie.mkv", "max_bytes": True}),
        _reply_case({"op": "extract_subs", "kind": "movies", "path": "movie.mkv", "max_bytes": 1.5}),
        _reply_case({"op": "extract_subs", "kind": "movies", "path": "movie.mkv", "max_bytes": "10"}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": 0, "end": 1}, busy="transfer"),
        _reply_case({"op": "extract_subs", "kind": "movies", "path": "movie.mkv", "max_bytes": 100}, busy="sub"),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": 1, "end": 3}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": 0, "end": 100}),
        _reply_case({"op": "range", "kind": "movies", "path": "/movie.mkv", "start": 0, "end": 0}),
        _reply_case({"op": "range", "kind": "movies", "path": "nested\\allowed.mkv", "start": 2, "end": 4}),
        _reply_case({"op": "range", "kind": "movies", "path": "nested/../movie.mkv", "start": 0, "end": 1}),
        _reply_case({"op": "range", "kind": "movies", "path": "movie.mkv", "start": 0, "end": 2}, setup=not_listed),
        _reply_case({"op": "extract_subs", "kind": "movies", "path": "movie.mkv", "max_bytes": 100}, setup=not_listed),
        _reply_case({"op": "range", "kind": "movies", "path": "escape.mkv", "start": 0, "end": 2}, setup=outside_symlink),
        _reply_case({"op": "extract_subs", "kind": "movies", "path": "escape.mkv", "max_bytes": 100}, setup=outside_symlink),
        _reply_case({"op": "range", "kind": "movies", "path": "escape.mkv", "start": 0, "end": 2}, setup=excluded_symlink, env_patterns=["excluded/"]),
        _reply_case({"op": "extract_subs", "kind": "movies", "path": "escape.mkv", "max_bytes": 100}, setup=excluded_symlink, env_patterns=["excluded/"]),
    ]


def main():
    builders = (
        ("fnmatch", build_fnmatch),
        ("exclude", build_exclude),
        ("kinoignore", build_kinoignore),
        ("junk", build_junk),
        ("lang", build_lang),
        ("guid", build_guid),
        ("nfo", build_nfo),
        ("merge", build_merge),
        ("lookup", build_lookup),
        ("mbps", build_mbps),
        ("probe", build_probe),
        ("reply", build_reply),
    )
    for name, builder in builders:
        cases = builder()
        _write_vectors(name, cases)
        print(f"{name}: {len(cases)} cases", file=sys.stderr)


if __name__ == "__main__":
    main()
