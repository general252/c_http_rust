# Top-level Makefile for chttp.
#
#   make                  release build of the Rust library (cdylib/staticlib/rlib)
#   make debug            debug build
#   make test             cargo test (unit + integration tests)
#   make smoke            build and run the C contract test (tests/c/smoke.c)
#   make check            fmt --check + clippy + cargo test
#   make example          build examples/echo against the library
#   make run              start the echo example (PORT=8080 REQUESTS=0)
#   make doc              build rustdoc
#   make clean            cargo clean, remove example and smoke binaries
#   make help             list targets
#
# Everything can be overridden from the command line, e.g.
#   make PROFILE=debug
#   make CC=clang CFLAGS="-O0 -g -I."
#
# MSVC users compile the C side with cl, see the notes in examples/Makefile.

CARGO      ?= cargo
CC         ?= cc
CFLAGS     ?= -O2 -g -Wall -Wextra -I.
LDFLAGS    ?=
LDLIBS     ?=
TARGET_DIR ?= target
PROFILE    ?= release
CLIPPY_FLAGS ?= -D warnings

ifeq ($(PROFILE),release)
CARGO_FLAGS := --release
else
CARGO_FLAGS :=
endif

LIBDIR := $(TARGET_DIR)/$(PROFILE)

ifeq ($(OS),Windows_NT)
EXE      := .exe
RUN_ENV  := PATH="$(abspath $(LIBDIR)):$$PATH"
SYS_LIBS := -lws2_32
else
EXE      :=
RUN_ENV  :=
SYS_LIBS :=
endif

# Pick whichever library artifact the build directory contains.
LIB := $(firstword $(wildcard $(LIBDIR)/chttp.dll.lib $(LIBDIR)/libchttp.dll.a \
       $(LIBDIR)/libchttp.a $(LIBDIR)/libchttp.so $(LIBDIR)/libchttp.dylib))

ifeq ($(strip $(LIB)),)
LIB     := -lchttp
LDFLAGS += -L$(LIBDIR)
endif

# Keep the smoke binary next to the shared library so Windows finds the DLL
# without extra PATH setup.
SMOKE_BIN := $(LIBDIR)/smoke$(EXE)

PORT     ?= 8080
REQUESTS ?= 0

.PHONY: all build release debug test smoke check fmt fmt-check clippy doc \
        example examples run clean help

all: build

build:
	$(CARGO) build $(CARGO_FLAGS)

release:
	$(CARGO) build --release

debug:
	$(CARGO) build

test:
	$(CARGO) test

fmt:
	$(CARGO) fmt --all

fmt-check:
	$(CARGO) fmt --all -- --check

clippy:
	$(CARGO) clippy --all-targets -- $(CLIPPY_FLAGS)

check: fmt-check clippy test

doc:
	$(CARGO) doc --no-deps

# C contract test: starts a real instance and drives the whole ABI.
smoke: $(SMOKE_BIN)
	$(RUN_ENV) ./$(SMOKE_BIN)

$(SMOKE_BIN): tests/c/smoke.c chttp.h | build
	$(CC) $(CFLAGS) -o $(SMOKE_BIN) tests/c/smoke.c $(LDFLAGS) $(LIB) $(LDLIBS) $(SYS_LIBS)

example:
	$(MAKE) -C examples LIBDIR=$(abspath $(LIBDIR))

examples: example

run: | build
	$(MAKE) -C examples run LIBDIR=$(abspath $(LIBDIR)) PORT=$(PORT) REQUESTS=$(REQUESTS)

clean:
	$(CARGO) clean
	$(MAKE) -C examples clean
	rm -f $(SMOKE_BIN)

help:
	@echo "Targets:"
	@echo "  build     cargo build ($(PROFILE))"
	@echo "  test      cargo test"
	@echo "  smoke     build and run tests/c/smoke.c"
	@echo "  check     fmt --check + clippy + test"
	@echo "  example   build examples/echo"
	@echo "  run       run the echo example (PORT=$(PORT) REQUESTS=$(REQUESTS))"
	@echo "  doc       cargo doc --no-deps"
	@echo "  clean     remove build artifacts"
