# Build the chttp C example.
#
# From this directory:
#   make                      # build ./echo (links ../target/release/chttp)
#   make LIBDIR=/path/to/lib  # link against another build directory
#   make run                  # start on port 8080
#   make clean
#
# The library file is auto-detected, so the same Makefile works for:
#   * Linux/macOS   libchttp.so / libchttp.dylib / libchttp.a
#   * MinGW/MSYS2   chttp.dll.lib (needs chttp.dll on PATH at run time)
#   * MSVC          use cl directly, see the comment at the bottom
#
# Override the toolchain with e.g. `make CC=clang`.

LIBDIR   ?= ../target/release
CC       ?= cc
CFLAGS   ?= -O2 -g -Wall -Wextra -I..
LDFLAGS  ?=
LDLIBS   ?=

ifeq ($(OS),Windows_NT)
EXE     := .exe
# The DLL lives in the build directory, make it visible to the child process.
RUN_ENV := PATH="$(LIBDIR):$$PATH"
# Windows loads DLLs from the executable's directory first; keep a fresh copy
# there so an outdated copy can never shadow the freshly built library.
DLL     := $(wildcard $(LIBDIR)/chttp.dll)
ifneq ($(strip $(DLL)),)
COPY_DLL := cp -f $(DLL) .
endif
else
EXE     :=
RUN_ENV :=
endif

TARGET := echo$(EXE)

# Pick whichever library artifact the given build directory contains.
LIB := $(firstword $(wildcard $(LIBDIR)/chttp.dll.lib $(LIBDIR)/libchttp.dll.a \
       $(LIBDIR)/libchttp.a $(LIBDIR)/libchttp.so $(LIBDIR)/libchttp.dylib))

ifeq ($(strip $(LIB)),)
LIB    := -lchttp
LDFLAGS += -L$(LIBDIR)
endif

.PHONY: all run clean

all: $(TARGET)

$(TARGET): echo.c ../chttp.h
	$(CC) $(CFLAGS) -o $@ echo.c $(LDFLAGS) $(LIB) $(LDLIBS)
	$(COPY_DLL)

# `make run REQUESTS=1` serves one request and exits (handy for a quick check).
# The tunnel server is written in the config literal in echo.c.
PORT     ?= 8080
REQUESTS ?= 0
run: $(TARGET)
	$(RUN_ENV) ./$(TARGET) $(PORT) $(REQUESTS)

clean:
	rm -f $(TARGET) $(if $(strip $(DLL)),chttp.dll,)

# MSVC equivalent (run from a Developer Command Prompt):
#   cl /nologo /W3 /I.. echo.c ..\target\release\chttp.dll.lib /Fe:echo.exe
