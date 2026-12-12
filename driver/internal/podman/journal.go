package podman

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"golang.org/x/sys/unix"
)

const currentFile = "podman-driver-current.json"

type journal struct {
	dir  string
	lock *os.File
}

type current struct {
	Version      int    `json:"version"`
	Installation string `json:"installation"`
	Socket       string `json:"socket"`
	Profile      string `json:"profile"`
	PlanDigest   string `json:"plan_digest"`
	SpecDigest   string `json:"spec_digest"`
	Nonce        string `json:"nonce"`
	ContainerID  string `json:"container_id,omitempty"`
	ActivateID   string `json:"activate_id"`
	StopID       string `json:"stop_id,omitempty"`
}

type receipt struct {
	Operation  string              `json:"operation"`
	Method     string              `json:"method"`
	Profile    string              `json:"profile"`
	PlanDigest string              `json:"plan_digest"`
	Container  string              `json:"container"`
	Activation string              `json:"activation"`
	Outcome    pb.OperationOutcome `json:"outcome"`
	Reason     string              `json:"reason,omitempty"`
	Revision   string              `json:"revision,omitempty"`
	ImportID   string              `json:"import_id,omitempty"`
	Cancel     bool                `json:"cancel_requested,omitempty"`
}

func (r receipt) matches(c *current) bool {
	return r.Profile == c.Profile && r.PlanDigest == c.PlanDigest &&
		r.Container == c.ContainerID && r.Activation == c.ActivateID
}

func openJournal(path string) (journal, error) {
	var meta unix.Stat_t
	if unix.Lstat(path, &meta) != nil || meta.Mode&unix.S_IFMT != unix.S_IFDIR ||
		meta.Uid != uint32(os.Geteuid()) || meta.Mode&0o777 != 0o700 {
		return journal{}, errors.New("journal needs an owner-only directory")
	}
	name := filepath.Join(path, "backend.lock")
	fd, err := unix.Open(name, unix.O_CREAT|unix.O_RDWR|unix.O_NOFOLLOW|unix.O_CLOEXEC|unix.O_NONBLOCK, 0o600)
	if err != nil {
		return journal{}, err
	}
	if err := unix.Fstat(fd, &meta); err != nil || meta.Mode&unix.S_IFMT != unix.S_IFREG ||
		meta.Uid != uint32(os.Geteuid()) || meta.Mode&0o777 != 0o600 || meta.Nlink != 1 ||
		unix.Flock(fd, unix.LOCK_EX|unix.LOCK_NB) != nil {
		unix.Close(fd)
		return journal{}, errors.New("untrusted or already locked Podman journal")
	}
	j := journal{path, os.NewFile(uintptr(fd), name)}
	for _, name := range []string{"podman-ownership.json", "podman-intent.json"} {
		if _, err := os.Lstat(filepath.Join(path, name)); !errors.Is(err, fs.ErrNotExist) {
			j.lock.Close()
			return journal{}, errors.New("existing Rust-owned workload or create intent requires reconciliation")
		}
	}
	return j, nil
}

func (j journal) read(name string, value any) (bool, error) {
	return j.readLimit(name, value, 16<<10)
}

func (j journal) readLimit(name string, value any, limit int64) (bool, error) {
	file, stat, err := openRegular(filepath.Join(j.dir, name))
	if errors.Is(err, fs.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	defer file.Close()
	if stat.Uid != uint32(os.Geteuid()) || stat.Mode&0o777 != 0o600 {
		return false, errors.New("untrusted journal record")
	}
	data, err := readBounded(file, limit)
	if err != nil {
		return false, err
	}
	return true, decodeStrict(data, value)
}

func (j journal) write(name string, value any) error {
	data, err := json.Marshal(value)
	if err != nil {
		return err
	}
	file, err := os.CreateTemp(j.dir, ".podman-driver-*")
	if err != nil {
		return err
	}
	defer os.Remove(file.Name())
	if _, err = file.Write(data); err == nil {
		err = file.Sync()
	}
	closeErr := file.Close()
	if err != nil {
		return err
	}
	if closeErr != nil {
		return closeErr
	}
	if err := os.Rename(file.Name(), filepath.Join(j.dir, name)); err != nil {
		return err
	}
	return j.sync()
}

func (j journal) sync() error {
	dir, err := os.Open(j.dir)
	if err != nil {
		return err
	}
	defer dir.Close()
	return dir.Sync()
}

func (j journal) clearCurrent() error {
	if err := os.Remove(filepath.Join(j.dir, currentFile)); err != nil {
		return err
	}
	return j.sync()
}

func receiptFile(operation string) string {
	return "podman-driver-op-" + hash([]byte(operation)) + ".json"
}

func (j journal) receiptFor(operation string) (*receipt, error) {
	var value receipt
	ok, err := j.read(receiptFile(operation), &value)
	if err != nil || !ok {
		return nil, err
	}
	if value.Operation != operation || !idPattern.MatchString(value.Profile) || !digestPattern.MatchString(value.PlanDigest) {
		return nil, errors.New("invalid operation receipt")
	}
	switch value.Method {
	case "import", "verify", "cancel-import", "delete-model":
		validOutcome := value.Outcome == inProgress || value.Outcome == success || value.Outcome == rejected || value.Outcome == cancelled
		if !digestPattern.MatchString(value.Revision) || value.Container != "" || value.Activation != "" || !validOutcome {
			break
		}
		if value.Method == "cancel-import" {
			if operationPattern.MatchString(value.ImportID) && value.ImportID != operation && !value.Cancel {
				return &value, nil
			}
		} else if value.ImportID == "" && (!value.Cancel || value.Method == "import") {
			return &value, nil
		}
	case "check":
		if value.Container == "" && value.Activation == "" && value.Outcome == inProgress && value.Reason == "" {
			return &value, nil
		}
	case "activate", "stop":
		if digestPattern.MatchString(value.Container) && operationPattern.MatchString(value.Activation) &&
			(value.Outcome == success || value.Outcome == rejected) {
			return &value, nil
		}
	}
	return nil, errors.New("invalid operation receipt")
}
