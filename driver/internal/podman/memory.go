package podman

import (
	"math"
	"strconv"
	"strings"
)

func memoryInfo(data []byte) (capacity, available *uint64) {
	return memoryField(data, "MemTotal:"), memoryField(data, "MemAvailable:")
}

func memoryField(data []byte, name string) *uint64 {
	var value *uint64
	for line := range strings.Lines(string(data)) {
		rest, match := strings.CutPrefix(line, name)
		if !match {
			continue
		}
		fields := strings.Fields(rest)
		if value != nil || len(fields) != 2 || fields[1] != "kB" {
			return nil
		}
		number, err := strconv.ParseUint(fields[0], 10, 64)
		if err != nil || number > math.MaxUint64/1024 {
			return nil
		}
		bytes := number * 1024
		value = &bytes
	}
	return value
}
