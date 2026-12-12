package kubernetes

import (
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"golang.org/x/sys/unix"
)

const stateFile = "kubernetes-driver-state.json"
const maxJournal = 16 << 20

var operationID = regexp.MustCompile(`^[a-zA-Z0-9][a-zA-Z0-9._:-]{0,127}$`)

type resource struct {
	Operation     string   `json:"operation"`
	Profile       string   `json:"profile"`
	Digest        string   `json:"digest"`
	Nonce         string   `json:"nonce"`
	UID           string   `json:"uid,omitempty"`
	Generation    int64    `json:"generation,omitempty"`
	StopOperation string   `json:"stop_operation,omitempty"`
	Deleting      bool     `json:"deleting,omitempty"`
	Children      []string `json:"children,omitempty"`
}

type operation struct {
	Action       string              `json:"action"`
	Target       string              `json:"target"`
	Outcome      pb.OperationOutcome `json:"outcome"`
	Reason       string              `json:"reason,omitempty"`
	Started      bool                `json:"started,omitempty"`
	VerifyDone   bool                `json:"verify_done,omitempty"`
	Cancel       bool                `json:"cancel,omitempty"`
	WorkerResult pb.OperationOutcome `json:"worker_result,omitempty"`
}

type journal struct {
	Version      int                   `json:"version"`
	Scope        string                `json:"scope"`
	Deployment   *resource             `json:"deployment,omitempty"`
	Job          *resource             `json:"job,omitempty"`
	Claim        *resource             `json:"claim,omitempty"`
	Runtime      *resource             `json:"runtime_config,omitempty"`
	Operations   map[string]*operation `json:"operations"`
	RuntimePlans []json.RawMessage     `json:"runtime_plans,omitempty"`
}

type journalFile struct {
	dir  string
	lock *os.File
}

func openJournal(path, scope string) (journalFile, journal, error) {
	var mode unix.Stat_t
	resolved, err := filepath.EvalSymlinks(path)
	if err != nil || resolved != path || unix.Lstat(path, &mode) != nil || mode.Mode&unix.S_IFMT != unix.S_IFDIR ||
		mode.Mode&0o777 != 0o700 || mode.Uid != uint32(os.Geteuid()) {
		return journalFile{}, journal{}, errors.New("journal requires a canonical owner-only directory")
	}
	name := filepath.Join(path, "backend.lock")
	fd, err := unix.Open(name, unix.O_CREAT|unix.O_RDWR|unix.O_NOFOLLOW|unix.O_CLOEXEC|unix.O_NONBLOCK, 0o600)
	if err != nil {
		return journalFile{}, journal{}, err
	}
	file := os.NewFile(uintptr(fd), name)
	if unix.Fstat(fd, &mode) != nil || mode.Mode&unix.S_IFMT != unix.S_IFREG ||
		mode.Mode&0o777 != 0o600 || mode.Uid != uint32(os.Geteuid()) || mode.Nlink != 1 ||
		unix.Flock(fd, unix.LOCK_EX|unix.LOCK_NB) != nil {
		file.Close()
		return journalFile{}, journal{}, errors.New("Kubernetes backend lock unavailable")
	}
	j := journalFile{dir: path, lock: file}
	state, err := j.read(scope)
	if err != nil {
		file.Close()
		return journalFile{}, journal{}, err
	}
	return j, state, nil
}

func (j journalFile) read(scope string) (journal, error) {
	list, err := os.ReadDir(j.dir)
	if err != nil {
		return journal{}, err
	}
	for _, file := range list {
		name := file.Name()
		if strings.HasPrefix(name, "kubernetes-") && strings.HasSuffix(name, ".json") && name != stateFile {
			return journal{}, errors.New("prior Kubernetes ownership records require reconciliation before handoff")
		}
	}
	empty := journal{Version: 1, Scope: scope, Operations: make(map[string]*operation)}
	fd, err := unix.Open(filepath.Join(j.dir, stateFile), unix.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK|unix.O_CLOEXEC, 0)
	if errors.Is(err, fs.ErrNotExist) {
		return empty, nil
	}
	if err != nil {
		return journal{}, err
	}
	file := os.NewFile(uintptr(fd), stateFile)
	defer file.Close()
	var info unix.Stat_t
	if unix.Fstat(fd, &info) != nil || info.Mode&unix.S_IFMT != unix.S_IFREG ||
		info.Mode&0o777 != 0o600 || info.Uid != uint32(os.Geteuid()) || info.Nlink != 1 {
		return journal{}, errors.New("invalid Kubernetes journal file permissions")
	}
	raw, err := readLimited(file, maxJournal)
	if err != nil {
		return journal{}, err
	}
	var state journal
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&state); err != nil || !json.Valid(raw) || state.Version != 1 || state.Scope != scope ||
		state.Operations == nil {
		return journal{}, errors.New("invalid Kubernetes driver journal")
	}
	for id, op := range state.Operations {
		if !operationID.MatchString(id) || op == nil || op.Action == "" || op.Target == "" || op.Outcome < success || op.Outcome > inProgress {
			return journal{}, errors.New("invalid Kubernetes operation record")
		}
	}
	for _, record := range []*resource{state.Deployment, state.Job, state.Runtime, state.Claim} {
		if record == nil {
			continue
		}
		if !operationID.MatchString(record.Operation) || state.Operations[record.Operation] == nil ||
			!digest(record.Nonce, 32) || !digest(record.Digest, 64) || !idFormat.MatchString(record.Profile) ||
			(record.StopOperation != "" && state.Operations[record.StopOperation] == nil) ||
			(record.UID != "" && !uidFormat.MatchString(record.UID)) || (record.Deleting && record.UID == "") {
			return journal{}, errors.New("invalid Kubernetes resource record")
		}
		for _, uid := range record.Children {
			if !uidFormat.MatchString(uid) {
				return journal{}, errors.New("invalid Kubernetes deletion record")
			}
		}
	}
	return state, nil
}

func (j journalFile) write(state *journal) error {
	raw, err := json.Marshal(state)
	if err != nil || len(raw) > maxJournal {
		return errors.New("could not encode Kubernetes journal")
	}
	file, err := os.CreateTemp(j.dir, ".kubernetes-state-*")
	if err != nil {
		return err
	}
	defer os.Remove(file.Name())
	_, err = file.Write(raw)
	if err == nil {
		err = file.Sync()
	}
	closeErr := file.Close()
	if err != nil {
		return err
	}
	if closeErr != nil {
		return closeErr
	}
	if err := os.Rename(file.Name(), filepath.Join(j.dir, stateFile)); err != nil {
		return err
	}
	dir, err := os.Open(j.dir)
	if err != nil {
		return err
	}
	defer dir.Close()
	return dir.Sync()
}

func newResource(id string, t *templates) (*resource, error) {
	var nonce [16]byte
	if _, err := rand.Read(nonce[:]); err != nil {
		return nil, err
	}
	return &resource{Operation: id, Profile: t.profile.Id, Digest: t.profile.PlanSha256, Nonce: hex.EncodeToString(nonce[:])}, nil
}
