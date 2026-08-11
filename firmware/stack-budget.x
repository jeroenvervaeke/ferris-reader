/* The JPEG decoder reaches roughly 28.5 KB on the shared executor stack. */
ASSERT(SIZEOF(.stack) >= 29000, "firmware stack budget fell below 29,000 bytes");
