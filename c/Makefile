CC ?= gcc

# Build with "make NATIVE=1" to optimize for the CPU of the build machine
NATIVE ?= 0
ifeq ($(NATIVE),1)
ARCH_CFLAGS := -march=native
endif

PKG_CFLAGS := $(shell pkg-config --cflags libcurl libpng zlib-ng libdeflate libzstd libtiff-4 libgeotiff 2>/dev/null)
PKG_LIBS   := $(shell pkg-config --libs libcurl libpng zlib-ng libdeflate libzstd libtiff-4 libgeotiff 2>/dev/null)

stitch: stitch.c
	$(CC) -g -Wall -Wextra -Wno-unused-parameter -O3 -pthread $(ARCH_CFLAGS) $(CFLAGS) $(LDFLAGS) -o stitch stitch.c $(PKG_CFLAGS) $(PKG_LIBS) -ljpeg -lm

clean:
	rm -f stitch

indent:
	clang-format -i -style="{BasedOnStyle: Google, IndentWidth: 8, UseTab: Always, AllowShortIfStatementsOnASingleLine: false, ColumnLimit: 0, ContinuationIndentWidth: 8, SpaceAfterCStyleCast: true, IndentCaseLabels: false, AllowShortBlocksOnASingleLine: false, AllowShortFunctionsOnASingleLine: false, SortIncludes: false}" stitch.c
