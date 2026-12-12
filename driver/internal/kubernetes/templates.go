package kubernetes

import (
	"maps"
	"net/netip"
	"reflect"
	"regexp"
	"slices"
	"strings"

	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	"k8s.io/apimachinery/pkg/util/validation"
)

const operationLabel = "strix-manager.io/operation"

var storageAnnotationValue = regexp.MustCompile(`^[a-z0-9._/-]{1,253}$`)

func dnsName(name string) bool {
	if len(validation.IsDNS1123Subdomain(name)) != 0 {
		return false
	}
	for label := range strings.SplitSeq(name, ".") {
		if len(label) > 63 {
			return false
		}
	}
	return true
}

func recordTemplate(template *unstructured.Unstructured, nonce string) *unstructured.Unstructured {
	out := template.DeepCopy()
	labels := maps.Clone(out.GetLabels())
	if labels == nil {
		labels = make(map[string]string)
	}
	labels[operationLabel] = nonce
	out.SetLabels(labels)
	return out
}

func matchesTemplate(actual, expected *unstructured.Unstructured, ip netip.Addr, deleting bool) bool {
	if actual == nil || expected == nil || actual.GetAPIVersion() != expected.GetAPIVersion() ||
		actual.GetKind() != expected.GetKind() || actual.GetNamespace() != expected.GetNamespace() ||
		actual.GetName() != expected.GetName() || actual.GetGenerateName() != "" ||
		!maps.Equal(actual.GetLabels(), expected.GetLabels()) {
		return false
	}
	for field := range actual.Object {
		switch field {
		case "apiVersion", "kind", "metadata", "status":
		case "spec":
			if expected.GetKind() == "ConfigMap" {
				return false
			}
		case "data", "binaryData", "immutable":
			if expected.GetKind() != "ConfigMap" {
				return false
			}
		default:
			return false
		}
	}
	metadata, ok := actual.Object["metadata"].(map[string]any)
	if !ok {
		return false
	}
	kind := expected.GetKind()
	annotations, _, err := unstructured.NestedStringMap(actual.Object, "metadata", "annotations")
	if err != nil {
		return false
	}
	if kind == "Deployment" && annotations["deployment.kubernetes.io/revision"] == "1" {
		delete(annotations, "deployment.kubernetes.io/revision")
	}
	if !maps.Equal(annotations, expected.GetAnnotations()) &&
		(kind != "PersistentVolumeClaim" || !validClaimAnnotations(metadata["annotations"])) {
		return false
	}
	for field, val := range metadata {
		switch field {
		case "name", "namespace", "labels", "uid", "resourceVersion", "generation", "creationTimestamp",
			"deletionTimestamp", "deletionGracePeriodSeconds", "managedFields", "generateName":
		case "annotations":
		case "ownerReferences":
			if !empty(val) {
				return false
			}
		case "finalizers":
			allowed := ""
			if kind == "PersistentVolumeClaim" {
				allowed = "kubernetes.io/pvc-protection"
			} else if deleting && actual.GetDeletionTimestamp() != nil {
				allowed = "foregroundDeletion"
			}
			if !empty(val) && (allowed == "" || !reflect.DeepEqual(val, []any{allowed})) {
				return false
			}
		default:
			return false
		}
	}
	if kind == "ConfigMap" {
		immutable, present := actual.Object["immutable"]
		return reflect.DeepEqual(actual.Object["data"], expected.Object["data"]) && empty(actual.Object["binaryData"]) &&
			(!present || immutable == false)
	}
	want, ok := expected.Object["spec"].(map[string]any)
	got, gotOK := actual.Object["spec"].(map[string]any)
	if !ok || !gotOK {
		return false
	}
	switch kind {
	case "Job":
		got = normalizeJob(actual, got)
		if got == nil {
			return false
		}
	case "PersistentVolumeClaim":
		if volume, exists := got["volumeName"]; exists {
			name, ok := volume.(string)
			if !ok || name != "" && !dnsName(name) {
				return false
			}
			got = maps.Clone(got)
			delete(got, "volumeName")
		}
	}
	return equivalent(got, want, defaults{kind: kind, ip: ip}, "/spec")
}

func empty(v any) bool {
	switch value := v.(type) {
	case nil:
		return true
	case map[string]any:
		return len(value) == 0
	case []any:
		return len(value) == 0
	}
	return false
}

func validClaimAnnotations(v any) bool {
	annotations, ok := v.(map[string]any)
	if !ok {
		return false
	}
	for key, raw := range annotations {
		value, ok := raw.(string)
		if !ok {
			return false
		}
		switch key {
		case "pv.kubernetes.io/bind-completed", "pv.kubernetes.io/bound-by-controller":
			if value != "yes" {
				return false
			}
		case "volume.kubernetes.io/storage-provisioner", "volume.beta.kubernetes.io/storage-provisioner", "volume.kubernetes.io/selected-node":
			if !storageAnnotationValue.MatchString(value) {
				return false
			}
		default:
			return false
		}
	}
	return true
}

func normalizeJob(actual *unstructured.Unstructured, spec map[string]any) map[string]any {
	uid, name := string(actual.GetUID()), actual.GetName()
	copy := actual.DeepCopy()
	labels, found, err := unstructured.NestedStringMap(copy.Object, "spec", "template", "metadata", "labels")
	if err != nil || !found {
		return nil
	}
	match := map[string]any{"matchLabels": map[string]any{"batch.kubernetes.io/controller-uid": uid}}
	if !reflect.DeepEqual(spec["selector"], match) || labels["batch.kubernetes.io/controller-uid"] != uid {
		return nil
	}
	for key, expected := range map[string]string{
		"job-name": name, "batch.kubernetes.io/job-name": name,
		"controller-uid": uid, "batch.kubernetes.io/controller-uid": uid,
	} {
		if label, ok := labels[key]; ok && label != expected {
			return nil
		}
		delete(labels, key)
	}
	unstructured.RemoveNestedField(copy.Object, "spec", "selector")
	if err := unstructured.SetNestedStringMap(copy.Object, labels, "spec", "template", "metadata", "labels"); err != nil {
		return nil
	}
	normalized, _, _ := unstructured.NestedMap(copy.Object, "spec")
	return normalized
}

type defaults struct {
	kind string
	ip   netip.Addr
}

func equivalent(actual, expected any, d defaults, path string) bool {
	switch want := expected.(type) {
	case map[string]any:
		got, ok := actual.(map[string]any)
		if !ok {
			return false
		}
		for key, val := range want {
			field, ok := got[key]
			if !ok || !equivalent(field, val, d, path+"/"+key) {
				return false
			}
		}
		for key, val := range got {
			if _, known := want[key]; !known && !d.allows(path, key, val, want) {
				return false
			}
		}
		return true
	case []any:
		got, ok := actual.([]any)
		return ok && slices.EqualFunc(got, want, func(a, b any) bool { return equivalent(a, b, d, path+"/*") })
	case int64:
		if got, ok := actual.(string); ok && strings.Contains(path, "/resources/") {
			return got == stringInt(want)
		}
	}
	return reflect.DeepEqual(actual, expected)
}

// Mirror the allowlist used by the separate validating admission process.
// The API may add these defaults but may not change the approved template.
func (d defaults) allows(path, field string, actual any, expected map[string]any) bool {
	match := path + "/" + field
	if d.kind == "Deployment" || d.kind == "Job" {
		switch match {
		case "/spec/template/metadata/creationTimestamp":
			return actual == nil
		case "/spec/template/spec/dnsPolicy":
			return actual == "ClusterFirst"
		case "/spec/template/spec/schedulerName":
			return actual == "default-scheduler"
		case "/spec/template/spec/terminationGracePeriodSeconds":
			return actual == int64(30)
		case "/spec/template/spec/serviceAccount":
			return actual == "strix-inference"
		case "/spec/template/spec/containers/*/terminationMessagePath":
			return actual == "/dev/termination-log"
		case "/spec/template/spec/containers/*/terminationMessagePolicy":
			return actual == "File"
		case "/spec/template/spec/volumes/*/emptyDir/medium":
			return actual == ""
		}
	}
	switch d.kind + ":" + match {
	case "Deployment:/spec/revisionHistoryLimit":
		return actual == int64(10)
	case "Deployment:/spec/progressDeadlineSeconds":
		return actual == int64(600)
	case "Deployment:/spec/template/spec/restartPolicy":
		return actual == "Always"
	case "Deployment:/spec/template/spec/containers/*/resources/requests":
		return expected["limits"] != nil && equivalent(actual, expected["limits"], d, match)
	case "Job:/spec/completionMode":
		return actual == "NonIndexed"
	case "Job:/spec/suspend", "Job:/spec/manualSelector":
		return actual == false
	case "Job:/spec/podReplacementPolicy":
		return actual == "TerminatingOrFailed"
	case "Service:/spec/clusterIPs":
		return reflect.DeepEqual(actual, []any{d.ip.String()})
	case "Service:/spec/ipFamilies":
		family := "IPv6"
		if d.ip.Is4() {
			family = "IPv4"
		}
		return reflect.DeepEqual(actual, []any{family})
	case "Service:/spec/ipFamilyPolicy":
		return actual == "SingleStack"
	case "Service:/spec/sessionAffinity":
		return actual == "None"
	case "Service:/spec/internalTrafficPolicy":
		return actual == "Cluster"
	case "PersistentVolumeClaim:/spec/volumeMode":
		return actual == "Filesystem"
	}
	return false
}
