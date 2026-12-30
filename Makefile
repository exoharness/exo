.PHONY: help firecracker-vm

help:
	@echo "firecracker-vm    Run the Linux VM that hosts Firecracker on macOS"

firecracker-vm:
	./support/firecracker/vm/vm.py run
