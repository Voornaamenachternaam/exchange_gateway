"""Unit tests for provision.py's bounded management-response reader.

Run with: python3 -m unittest discover -s tests/stalwart -p 'provision_tests.py'

The reader is the only place provision.py touches an untrusted response body, so
its bound is pinned AT the ceiling and one byte past it, and the read size is
asserted so an off-by-one (reading `limit` instead of `limit + 1`) cannot make
an exactly-at-the-ceiling body look truncated.
"""

import io
import unittest

import provision


class _RecordingStream(io.BytesIO):
    """A stream that records every requested read size."""

    def __init__(self, data: bytes) -> None:
        super().__init__(data)
        self.read_sizes: list[int] = []

    def read(self, size: int = -1) -> bytes:  # noqa: D401 - io protocol
        self.read_sizes.append(size)
        return super().read(size)


class ReadBoundedTests(unittest.TestCase):
    def test_exactly_the_limit_is_accepted(self) -> None:
        stream = _RecordingStream(b"x" * provision.MAX_MANAGEMENT_BODY_BYTES)
        data = provision.read_bounded(stream)
        self.assertEqual(len(data), provision.MAX_MANAGEMENT_BODY_BYTES)

    def test_one_byte_past_the_limit_is_rejected(self) -> None:
        stream = _RecordingStream(b"x" * (provision.MAX_MANAGEMENT_BODY_BYTES + 1))
        with self.assertRaises(SystemExit):
            provision.read_bounded(stream)

    def test_reader_requests_at_most_limit_plus_one(self) -> None:
        stream = _RecordingStream(b"x")
        provision.read_bounded(stream)
        self.assertEqual(
            stream.read_sizes,
            [provision.MAX_MANAGEMENT_BODY_BYTES + 1],
            "the reader must probe exactly one byte past the ceiling",
        )

    def test_small_custom_limit_boundary(self) -> None:
        self.assertEqual(len(provision.read_bounded(_RecordingStream(b"abcd"), 4)), 4)
        # Build the stream OUTSIDE the assertRaises block so the block holds
        # exactly ONE invocation that can raise: a second callable inside it
        # makes it ambiguous which one the assertion caught.
        over = _RecordingStream(b"abcde")
        with self.assertRaises(SystemExit):
            provision.read_bounded(over, 4)


if __name__ == "__main__":
    unittest.main()
