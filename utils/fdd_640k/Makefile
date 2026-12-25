fdd_640k.rom: fdd_640k.asm ../bios/floppy_script.inc ../bios/slave_eoi.inc
	nasm -f bin -o $@ $<

clean:
	rm -f fdd_640k.rom

.PHONY: clean
