# Build test386.bin from the test386.asm git submodule under upstream/.
# Run `git submodule update --init` once to check out the submodule.
# Our configuration.asm (next to this Makefile) is picked up first via the
# include search order.
#
# The build copies the license and the POST 0xEE reference output next to
# the binary. The test needs only these checked-in files.
#
# The upstream sources need NASM 2.16. NASM 3.02 rejects them. Pass another
# assembler with `make NASM=/path/to/nasm`.
#
# Usage: run `make` from this directory.

UPSTREAM := upstream
NASM     := nasm

all: test386.bin COPYING test386-EE-reference.txt

test386.bin: configuration.asm $(wildcard $(UPSTREAM)/src/*.asm) $(wildcard $(UPSTREAM)/src/tests/*.asm)
	$(NASM) -i./ -i$(UPSTREAM)/src/ -f bin $(UPSTREAM)/src/test386.asm \
	        -w-all -l test386.lst -o test386.bin

COPYING: $(UPSTREAM)/COPYING
	cp $< $@

test386-EE-reference.txt: $(UPSTREAM)/test386-EE-reference.txt
	cp $< $@

clean:
	rm -f test386.lst

.PHONY: all clean
