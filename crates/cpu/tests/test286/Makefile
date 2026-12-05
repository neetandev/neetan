# Build test286.bin from the test286.asm git submodule under upstream/.
# Run `git submodule update --init` once to check out the submodule.
# The configuration is passed as explicit NASM defines below.
#
# The build copies the license and the POST 0xEE reference output next to
# the binary. The test needs only these checked-in files.
#
# The ROM embeds its release date from the NASM __DATE__ macro. The build
# sets __DATE__ to the commit date of the submodule HEAD. Identical sources
# then give an identical binary on every build day.
#
# The upstream sources need NASM 2.16. NASM 3.02 rejects them. Pass another
# assembler with `make NASM=/path/to/nasm`. NASM 2.16 reports the absolute
# word references of the flat binary as section-crossing relocations under
# -Wall. The build disables this one warning.
#
# Usage: run `make` from this directory.

UPSTREAM := upstream
NASM     := nasm

RELEASE_DATE := $(shell git -C $(UPSTREAM) log -1 --format=%cs)

DEFINES := -DPOST_PORT=0x190 \
           -DOUT_PORT=0x191 \
           -DTRACE_ARITH=1 \
           -DINJECT_FAILURE=0 \
           -DRESET_ON_TRIPLE_FAULT=1 \
           '-D__DATE__="$(RELEASE_DATE)"'

all: test286.bin COPYING test286-EE-reference.txt

test286.bin: Makefile $(wildcard $(UPSTREAM)/src/*.asm) $(wildcard $(UPSTREAM)/src/*.inc) $(wildcard $(UPSTREAM)/src/tests/*.inc)
	$(NASM) -I$(UPSTREAM)/src/ -f bin -Wall -Werror -w-reloc-abs-word $(DEFINES) \
	        -l test286.lst -o test286.bin $(UPSTREAM)/src/test286.asm

COPYING: $(UPSTREAM)/COPYING
	cp $< $@

test286-EE-reference.txt: $(UPSTREAM)/test286-EE-reference.txt
	cp $< $@

clean:
	rm -f test286.lst

.PHONY: all clean
