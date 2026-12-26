BUILD      := build
HOST_BIN   := $(BUILD)/hamn
CARGO_PROFILE ?= release
# x-release-please-start-version
VERSION    ?= 0.4.2
# x-release-please-end
VERSION_STAMP := $(BUILD)/.hamn-version
# tools/hamn-dev publishes build/hamn and runs the host regression suites.
HAMN_DEV := $(or $(CARGO_TARGET_DIR),target)/$(if $(filter dev,$(CARGO_PROFILE)),debug,$(CARGO_PROFILE))/hamn-dev
WORKSPACE_LIVE_CACHE ?= $(HOME)/.hamn/cache
PREFIX     ?= $(HOME)/.local
BINDIR     ?= $(PREFIX)/bin
DATADIR    ?= $(PREFIX)/share/hamn/src

MACOS_MIN  := 13.0
CFLAGS     := -std=c11 -Wall -Wextra -O2 -g \
              -Werror=implicit-function-declaration \
              -MMD -MP \
              -mmacosx-version-min=$(MACOS_MIN) \
              -DHAVE_CONFIG_H \
              -Ihost -Ivendor -Ivendor/libyaml/include
LDFLAGS    := -framework Virtualization -framework Foundation -framework CoreServices \
              -framework IOKit -lz \
              -mmacosx-version-min=$(MACOS_MIN)
ifneq ($(strip $(SDKROOT)),)
CFLAGS     += -isysroot $(SDKROOT)
LDFLAGS    += -isysroot $(SDKROOT)
endif
OBJCFLAGS  := $(filter-out -std=c11,$(CFLAGS)) -fobjc-arc

HOST_C_SRCS := $(wildcard host/*.c host/cmd/*.c host/core/*.c host/image/*.c \
                          host/seed/*.c host/sshmgr/*.c host/fwd/*.c \
                          host/vmrun/*.c host/service/*.c host/util/*.c) \
               vendor/cjson/cJSON.c $(wildcard vendor/libyaml/src/*.c)
HOST_M_SRCS := $(wildcard host/vz/*.m)
HOST_OBJS   := $(patsubst %.c,$(BUILD)/%.o,$(HOST_C_SRCS)) \
               $(patsubst %.m,$(BUILD)/%.o,$(HOST_M_SRCS))
HOST_DEPS   := $(HOST_OBJS:.o=.d)
HOST_TEST_OBJS := $(filter-out $(BUILD)/host/main.o,$(HOST_OBJS))
# Only these objects compile in the release version, so a version change
# rebuilds them and relinks instead of rebuilding the whole C core.
VERSION_CFLAGS := -DHAMN_VERSION=\"$(VERSION)\"
VERSIONED_OBJS := $(BUILD)/host/cmd/cmd_update.o $(BUILD)/host/cmd/cmd_diagnostics.o \
	$(BUILD)/host/core/control.o
$(VERSIONED_OBJS): CFLAGS += $(VERSION_CFLAGS)
LIFECYCLE_LOCK_TEST := $(BUILD)/tests/test_lifecycle_lock
VMRUN_IDENTITY_TEST := $(BUILD)/tests/test_vmrun_identity
CTLSOCK_TEST := $(BUILD)/tests/test_ctlsock
CONSOLE_TEST := $(BUILD)/tests/test_console
VM_OWNER_TEST := $(BUILD)/tests/test_vm_owner
CAPPED_LOG_TEST := $(BUILD)/tests/test_capped_log
SERVICE_LIFECYCLE_TEST := $(BUILD)/tests/test_service_lifecycle
SERVICE_LAUNCHD_TEST := $(BUILD)/tests/test_service_launchd
SERVICE_MACHINE_TEST := $(BUILD)/tests/test_service_machine
SERVICE_RELAY_TEST := $(BUILD)/tests/test_service_relay
SERVICE_MESH_TEST := $(BUILD)/tests/test_service_mesh
# A name that core/lifecycle.c takes for a hamn process.
SERVICE_RUN_TEST := $(BUILD)/tests/test_service_run/hamn
SERVICE_BOOTKIT_TEST := $(BUILD)/tests/test_service_bootkit
SERVICE_IMAGE_TEST := $(BUILD)/tests/test_service_image
SERVICE_DEFINITION_TEST := $(BUILD)/tests/test_service_definition
SERVICE_RECORD_TEST := $(BUILD)/tests/test_service_record
SERVICE_POLICY_TEST := $(BUILD)/tests/test_service_policy
SERVICE_PATTERNS_TEST := $(BUILD)/tests/test_service_patterns
SERVICE_DEFINITION_FAULTS_TEST := $(BUILD)/tests/test_service_definition_faults
SERVICE_APPLY_TEST := $(BUILD)/tests/test_service_apply
SERVICE_CONTROL_TEST := $(BUILD)/tests/test_service_control
SERVICE_REPLACE_TEST := $(BUILD)/tests/test_service_replace
# What vm list, vm status, vm logs and vm schema tell about services.
SERVICE_VIEW_TESTS := $(BUILD)/tests/test_service_observe \
	$(BUILD)/tests/test_service_log_tail $(BUILD)/tests/test_service_schema
FS_TEST := $(BUILD)/tests/test_fs
SEED_MOUNTS_TEST := $(BUILD)/tests/test_cloudinit_mounts
PROVISION_TEST := $(BUILD)/tests/test_provision
DEPLOYMENT_FINGERPRINT_TEST := $(BUILD)/tests/test_guest_deployment_fingerprint
DEPLOYMENT_RECOVERY_TEST := $(BUILD)/tests/test_deployment_recovery
GUEST_FILESYSTEM_TEST := $(BUILD)/tests/test_guest_filesystem
GUEST_PANIC_TEST := $(BUILD)/tests/test_guest_panic
VZ_DISK_CONFIG_TEST := $(BUILD)/tests/test_vz_disk_config
MANAGED_GUEST_IMAGE_TEST := $(BUILD)/tests/test_managed_guest_image
SSH_OPTIONS_TEST := $(BUILD)/tests/test_ssh_options
PROFILE_READ_TEST := $(BUILD)/tests/test_profile_read
SERVICE_FOLDERS_TEST := $(BUILD)/tests/test_service_folders
PROFILE_APPLY_TEST := $(BUILD)/tests/test_profile_apply
PROFILE_APPLY_FAULTS_TEST := $(BUILD)/tests/test_profile_apply_faults
PROFILE_PURGE_TEST := $(BUILD)/tests/test_profile_purge
ADMISSION_TEST := $(BUILD)/tests/test_admission
WORKSPACE_TEST := $(BUILD)/tests/test_workspace
VMRUN_WORKSPACE_TEST := $(BUILD)/tests/test_vmrun_workspace
PROFILE_YAML_FAULTS_TEST := $(BUILD)/tests/test_profile_yaml_faults
START_DOCKER_CONTEXT_RETRY_TEST := $(BUILD)/tests/test_start_docker_context_retry
GUEST_WAIT_DEADLINES_TEST := $(BUILD)/tests/test_guest_wait_deadlines
RAW_CACHE_TEST := $(BUILD)/tests/test_raw_cache
# HAMN_TEST_SANITIZERS=1 builds the raw cache test and the service tests
# with ASan and UBSan.
SANITIZER_CFLAGS := -fsanitize=address,undefined -fno-omit-frame-pointer
RAW_CACHE_TEST_CFLAGS := -std=c11 -Wall -Wextra -Werror=implicit-function-declaration \
	-Wno-deprecated-declarations -DHAMN_TEST -Ihost \
	$(if $(filter 1,$(HAMN_TEST_SANITIZERS)),$(SANITIZER_CFLAGS))
SERVICE_TEST_CFLAGS := $(if $(filter 1,$(HAMN_TEST_SANITIZERS)),$(SANITIZER_CFLAGS))
# Holds these flags, so that other ones build the tests again.
SANITIZER_STAMP := $(BUILD)/.hamn-test-sanitizers

-include $(HOST_DEPS)

.PHONY: FORCE host hamn-dev helper-kit install clean test-portable test-qcow2 test-control \
	test-profile-state test-guest-deployment test-diagnostics test-install \
	test-uninstall test-update test-release-artifacts test-hosted-validation \
	test-release-gate test-release-publish \
	test-release-version \
	test-release-request \
	test-kubernetes-cli test-core-quality test-public-export test-release-repository-preflight \
	test-port-forwarding test-workflows test-local-macos \
	$(test-control_PARTS) $(test-install_PARTS) $(test-update_PARTS) \
	check-ci-macos-shards print-ci-macos-shards test-control-tui test-workspace-live \
	test-update-ux-redirected test-update-ux-pty \
	release-candidate release-gate release-hosted-validation release-validate-manifest

FORCE:

host: $(HOST_BIN)

$(VERSION_STAMP): FORCE
	@mkdir -p $(dir $@)
	@if ! test -f $@ || ! test "$$(cat $@)" = "$(VERSION)"; then \
		printf '%s\n' "$(VERSION)" > $@.tmp; \
		mv $@.tmp $@; \
	fi

$(VERSIONED_OBJS): $(VERSION_STAMP)

$(SANITIZER_STAMP): FORCE
	@mkdir -p $(dir $@)
	@if ! test -f $@ || ! test "$$(cat $@)" = "$(SERVICE_TEST_CFLAGS)"; then \
		printf '%s\n' "$(SERVICE_TEST_CFLAGS)" > $@.tmp; \
		mv $@.tmp $@; \
	fi

install: host
	$(HOST_BIN) __install-support install "$(HOST_BIN)" "$(BINDIR)" "$(DATADIR)"

$(BUILD)/libhamn_core.a: $(HOST_OBJS)
	@mkdir -p $(dir $@)
	rm -f $@.tmp
	ar rcs $@.tmp $(HOST_OBJS)
	mv $@.tmp $@

# The same deployment target as the product build, so both builds reuse one
# set of dependency artifacts.
hamn-dev:
	MACOSX_DEPLOYMENT_TARGET=$(MACOS_MIN) cargo build --locked --profile $(CARGO_PROFILE) -p hamn-dev

# make helper-kit AMD64=FILE ARM64=FILE OUT=DIR writes the helper kit that
# HAMN_HELPER_KIT_DIR gives to a Linux or Windows build. The files are what
# make -C guest helper gives for each architecture.
helper-kit: hamn-dev
	@test -n "$(AMD64)" && test -n "$(ARM64)" && test -n "$(OUT)" || { \
		echo "helper-kit: set AMD64, ARM64 and OUT" >&2; exit 2; }
	$(HAMN_DEV) release helper-kit "$(AMD64)" "$(ARM64)" "$(OUT)"

$(HOST_BIN): FORCE host/entitlements.plist hamn-dev
	MACOSX_DEPLOYMENT_TARGET=$(MACOS_MIN) $(HAMN_DEV) build-host $@ $(VERSION) $(CARGO_PROFILE)

$(BUILD)/%.o: %.c
	@mkdir -p $(dir $@)
	clang $(CFLAGS) -c $< -o $@

$(BUILD)/%.o: %.m
	@mkdir -p $(dir $@)
	clang $(OBJCFLAGS) -c $< -o $@

$(LIFECYCLE_LOCK_TEST): tests/host/test_lifecycle_lock.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

$(VMRUN_IDENTITY_TEST): tests/host/test_vmrun_identity.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

$(CTLSOCK_TEST): tests/host/test_ctlsock.c host/vmrun/ctlsock.c \
                host/vmrun/ctlsock.h
	@mkdir -p $(dir $@)
	clang -DHAMN_TEST $(filter-out -MMD -MP,$(CFLAGS)) $< \
		host/vmrun/ctlsock.c -framework Foundation -o $@

$(CONSOLE_TEST): tests/host/test_console.c host/vmrun/console.c \
                host/vmrun/console.h host/vmrun/pipe_relay.c \
                host/vmrun/pipe_relay.h host/core/log.c host/core/log.h
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< host/vmrun/console.c \
		host/vmrun/pipe_relay.c host/core/log.c vendor/cjson/cJSON.c -o $@

$(VM_OWNER_TEST): tests/host/test_vm_owner.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

$(CAPPED_LOG_TEST): tests/host/test_capped_log.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

# The test includes lifecycle.c, to stop it between two steps.
$(SERVICE_LIFECYCLE_TEST): tests/host/test_service_lifecycle.c \
		host/core/lifecycle.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) $< \
		$(filter-out $(BUILD)/host/core/lifecycle.o,$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# The test includes launchd.c, with deadlines and a launchd of its own.
$(SERVICE_LAUNCHD_TEST): tests/host/test_service_launchd.c \
		host/service/launchd.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) $< \
		$(filter-out $(BUILD)/host/service/launchd.o,$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

$(SERVICE_MACHINE_TEST): tests/host/test_service_machine.c host/service/machine.c \
		host/service/machine.h
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) $< \
		host/service/machine.c -o $@

# The test includes relay.c, to make its system calls fail, and joins it with
# the relay of hamn-init, the other end of the same frames.
SERVICE_RELAY_TEST_SRCS := host/service/frame.c guest/init/relay.c \
		guest/init/frame.c
$(SERVICE_RELAY_TEST): tests/host/test_service_relay.c host/service/relay.c \
		host/service/relay.h host/service/machine.h host/service/frame.h \
		guest/init/relay.h guest/init/frame.h \
		guest/tests/init_frame_golden.h $(SERVICE_RELAY_TEST_SRCS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) -Iguest \
		$< $(SERVICE_RELAY_TEST_SRCS) -o $@

# The test includes mesh.c, so that its system calls can be made to fail.
$(SERVICE_MESH_TEST): tests/host/test_service_mesh.c host/service/mesh.c \
		host/service/mesh.h $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) $< \
		$(filter-out $(BUILD)/host/service/mesh.o,$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# The test includes image.c, so that its system calls can be made to fail.
$(SERVICE_IMAGE_TEST): tests/host/test_service_image.c host/service/image.c \
		host/service/image.h $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) $< \
		$(filter-out $(BUILD)/host/service/image.o,$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# The sources that parse are compiled into these tests a second time, for the
# sanitizers.
SERVICE_SETTINGS_SRCS := host/service/definition.c \
	host/service/definition_parse.c host/service/record.c \
	host/core/profile.c host/core/yaml_scan.c
# The test includes it, so that its reads and writes can be made to fail.
$(SERVICE_RECORD_TEST): SERVICE_INCLUDED_SRCS := host/service/record.c
$(SERVICE_DEFINITION_TEST) $(SERVICE_RECORD_TEST) \
		$(SERVICE_PATTERNS_TEST): $(BUILD)/tests/%: \
		tests/host/%.c $(SERVICE_SETTINGS_SRCS) $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) $< \
		$(filter-out $(SERVICE_INCLUDED_SRCS),$(SERVICE_SETTINGS_SRCS)) \
		$(filter-out $(SERVICE_SETTINGS_SRCS:%.c=$(BUILD)/%.o),$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# Everything behind the interface for Rust, compiled again for the sanitizers.
SERVICE_POLICY_SRCS := host/service/policy.c host/service/machine.c \
	host/service/schema.c host/core/admission_decide.c \
	$(SERVICE_SETTINGS_SRCS)
$(SERVICE_POLICY_TEST): tests/host/test_service_policy.c host/service/policy.h \
		$(SERVICE_POLICY_SRCS) $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) $< \
		$(SERVICE_POLICY_SRCS) \
		$(filter-out $(SERVICE_POLICY_SRCS:%.c=$(BUILD)/%.o),$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# Whatever allocates in the policy code is compiled into this test again, with
# the allocator renamed to functions of the test that fail on request.
SERVICE_FAULTS_SRCS := host/service/policy.c host/service/definition_parse.c \
	vendor/libyaml/src/api.c
$(SERVICE_DEFINITION_FAULTS_TEST): tests/host/test_service_definition_faults.c \
		host/service/policy.h $(SERVICE_FAULTS_SRCS) $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) \
		$(foreach name,malloc calloc realloc strdup free,-D$(name)=fault_$(name)) \
		$< $(SERVICE_FAULTS_SRCS) \
		$(filter-out $(SERVICE_FAULTS_SRCS:%.c=$(BUILD)/%.o),$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# Its cases are those of control/service/folders.rs.
$(SERVICE_FOLDERS_TEST): tests/host/test_service_folders.c \
		tests/host/service_folders.txt $(SERVICE_SETTINGS_SRCS) $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) $< \
		$(SERVICE_SETTINGS_SRCS) \
		$(filter-out $(SERVICE_SETTINGS_SRCS:%.c=$(BUILD)/%.o),$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# The process of a service is compiled for this test a second time, with the
# VM, launchd, the boot kit, admission and the writes that shall fail renamed
# to functions of the test, and with shorter times.
SERVICE_RUN_FAKES := vz_vm_create vz_vm_listen vz_vm_start_async \
	vz_vm_force_stop_async vz_vm_connect vz_vm_release vz_runloop \
	service_sockets_take service_job_unregister service_bootkit_prepare \
	service_image_load admission_admit vm_owner_write_identity \
	vm_owner_serve_control service_outcome_write IORegisterForSystemPower \
	IONotificationPortSetDispatchQueue
SERVICE_RUN_SRCS := host/cmd/cmd_service_run.c host/service/run.c \
	host/service/run_forward.c host/service/run_guest.c \
	host/service/run_steps.c
$(SERVICE_RUN_TEST): tests/host/test_service_run.c $(SERVICE_RUN_SRCS) \
		$(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	set -e; for source in $(SERVICE_RUN_SRCS); do \
		clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) \
			-DSERVICE_RUN_LIMITS=test_limits -DSERVICE_IDLE_UNIT_MS=20 \
			-DSERVICE_FORWARD_OPEN_MS=3000 -DSERVICE_LEFTOVER_MS=3000 \
			-DSERVICE_RUN_LINGER_MS=500 \
			$(foreach name,$(SERVICE_RUN_FAKES),-D$(name)=fake_$(name)) \
			-c $$source -o $@.$$(basename $$source .c).o; \
	done
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) \
		tests/host/test_service_run.c \
		$(foreach source,$(SERVICE_RUN_SRCS),$@.$(basename $(notdir $(source))).o) \
		$(filter-out $(SERVICE_RUN_SRCS:%.c=$(BUILD)/%.o),$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# The log reader is compiled with its HAMN_TEST hook, the others for the
# sanitizers.
SERVICE_VIEW_SRCS := host/service/observe.c host/service/log_tail.c \
	host/service/schema.c host/core/control.c
$(SERVICE_VIEW_TESTS): $(BUILD)/tests/%: tests/host/%.c \
		$(SERVICE_VIEW_SRCS) $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang -DHAMN_TEST $(filter-out -MMD -MP,$(CFLAGS)) $(VERSION_CFLAGS) \
		$(SERVICE_TEST_CFLAGS) \
		$< $(SERVICE_VIEW_SRCS) \
		$(filter-out $(SERVICE_VIEW_SRCS:%.c=$(BUILD)/%.o),$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# The tests are image.c, bootkit.c and launchctl themselves, and the sources
# that ask for a VM get their answer. Their deadlines are shorter. In the test
# of replacements every step that can fail goes through the test as well.
SERVICE_CONTROL_SRCS := host/service/start.c host/service/control.c \
	host/service/prepare.c host/service/replace.c host/service/record.c \
	host/service/failure.c host/core/apply.c
$(SERVICE_REPLACE_TEST): SERVICE_STEPS := $(foreach step,fs_write_file_atomic \
	operation_begin service_definition_save \
	service_registration_lock_acquire vm_lifecycle_lock_acquire_within \
	profile_mutation_lock service_job_register service_job_unregister \
	service_job_registered service_job_start service_disk_wait_free, \
	-D$(step)=step_$(step))
$(SERVICE_CONTROL_TEST) $(SERVICE_REPLACE_TEST): $(BUILD)/tests/%: \
		tests/host/%.c tests/host/helpers/service_world.h \
		$(SERVICE_CONTROL_SRCS) $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) \
		-Dvm_process_probe=fake_vm_process_probe \
		-Dvm_live_state=fake_vm_live_state \
		-Dvm_process_wait_gone=fake_vm_process_wait_gone \
		-Dproc_start_identity=fake_proc_start_identity $(SERVICE_STEPS) \
		-DSTART_SERVICE_MS=20000 -DSTART_MARGIN_MS=20000 \
		-DSTOPPING_MS=3000 -DCONNECT_MS=1000 -DUNDO_LOCK_MS=10000 \
		-DIDENTIFY_MS=500 \
		-DLOCK_LOOK_MS=50 -DEND_MS=30000 -DVM_END_MS=200 \
		$< $(SERVICE_CONTROL_SRCS) \
		$(filter-out $(SERVICE_CONTROL_SRCS:%.c=$(BUILD)/%.o) \
			$(BUILD)/host/service/image.o \
			$(BUILD)/host/service/bootkit.o,$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

# apply.c is compiled into this test a second time: the save and the VM probe
# are functions of the test.
$(SERVICE_APPLY_TEST): tests/host/test_service_apply.c host/core/apply.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) \
		-Dservice_definition_save=fault_service_definition_save \
		-Dvm_process_probe=fault_vm_process_probe \
		tests/host/test_service_apply.c host/core/apply.c \
		$(filter-out $(BUILD)/host/core/apply.o,$(HOST_TEST_OBJS)) $(LDFLAGS) -o $@

# The seam program also writes the fixture kit, which the second program embeds
# as build.rs embeds a real one.
$(SERVICE_BOOTKIT_TEST): tests/host/test_service_bootkit.c \
		host/service/bootkit.c host/service/bootkit.h $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang -DHAMN_TEST $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) \
		$< host/service/bootkit.c \
		$(filter-out $(BUILD)/host/service/bootkit.o,$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

$(SERVICE_BOOTKIT_TEST)-embedded: tests/host/test_service_bootkit.c \
		$(SERVICE_BOOTKIT_TEST) $(HOST_TEST_OBJS)
	rm -rf $@-kit
	$(SERVICE_BOOTKIT_TEST) --write $@-kit
	clang $(filter-out -MMD -MP,$(CFLAGS)) $(SERVICE_TEST_CFLAGS) $< \
		$(HOST_TEST_OBJS) $(LDFLAGS) -o $@ \
		-sectcreate __HAMN_KIT __manifest $@-kit/manifest \
		-sectcreate __HAMN_KIT __kernel $@-kit/kernel.gz \
		-sectcreate __HAMN_KIT __initrd $@-kit/initrd

$(FS_TEST): tests/host/test_fs.c host/util/fs.c host/util/fs.h
	@mkdir -p $(dir $@)
	clang -DHAMN_TEST $(filter-out -MMD -MP,$(CFLAGS)) $< host/util/fs.c -o $@

$(SEED_MOUNTS_TEST): tests/host/test_cloudinit_mounts.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

$(PROVISION_TEST): tests/host/test_provision.c host/core/provision.c \
	host/core/provision.h host/core/profile.h host/sshmgr/ssh.h host/util/fs.c
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< host/core/provision.c \
		host/util/fs.c -o $@

$(DEPLOYMENT_RECOVERY_TEST): tests/host/test_deployment_recovery.c \
		host/core/deployment_recovery.h
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< -o $@

$(DEPLOYMENT_FINGERPRINT_TEST): tests/host/test_guest_deployment_fingerprint.c \
		$(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

# The test substitutes its own extractor for raw_cache.c's qcow2_extract_fd.
$(RAW_CACHE_TEST): tests/host/test_raw_cache.c host/image/raw_cache.c \
		host/image/disk.c host/image/qcow2.c FORCE
	@mkdir -p $(dir $@)
	clang $(RAW_CACHE_TEST_CFLAGS) -Dqcow2_extract_fd=test_extract \
		-c host/image/raw_cache.c -o $@-raw_cache.o
	clang $(RAW_CACHE_TEST_CFLAGS) tests/host/test_raw_cache.c host/image/disk.c \
		host/image/qcow2.c $@-raw_cache.o -lz -o $@

$(SERVICE_LIFECYCLE_TEST) $(SERVICE_LAUNCHD_TEST) $(SERVICE_MACHINE_TEST) \
$(SERVICE_RELAY_TEST) $(SERVICE_MESH_TEST) $(SERVICE_IMAGE_TEST) \
$(SERVICE_DEFINITION_TEST) $(SERVICE_RECORD_TEST) $(SERVICE_POLICY_TEST) \
$(SERVICE_PATTERNS_TEST) $(SERVICE_DEFINITION_FAULTS_TEST) \
$(SERVICE_FOLDERS_TEST) $(SERVICE_RUN_TEST) $(SERVICE_VIEW_TESTS) \
$(SERVICE_CONTROL_TEST) $(SERVICE_REPLACE_TEST) $(SERVICE_APPLY_TEST) \
$(SERVICE_BOOTKIT_TEST) $(SERVICE_BOOTKIT_TEST)-embedded: $(SANITIZER_STAMP)

$(MANAGED_GUEST_IMAGE_TEST): tests/host/test_managed_guest_image.c \
		$(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

$(SSH_OPTIONS_TEST): tests/host/test_ssh_options.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

$(GUEST_FILESYSTEM_TEST): tests/host/test_guest_filesystem.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

$(GUEST_PANIC_TEST): tests/host/test_guest_panic.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

# Objective-C, so it can read the disk attachments back from the framework.
$(VZ_DISK_CONFIG_TEST): tests/host/test_vz_disk_config.m $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(OBJCFLAGS)) $< $(HOST_TEST_OBJS) \
		$(LDFLAGS) -o $@

# Compiles every host source itself, including VERSIONED_OBJS' sources.
$(START_DOCKER_CONTEXT_RETRY_TEST): tests/host/test_start_docker_context_retry.c \
		host/cmd/cmd_start.c $(HOST_C_SRCS) $(VERSION_STAMP)
	@mkdir -p $(dir $@)
	clang -DHAMN_TEST $(filter-out -MMD -MP,$(CFLAGS)) $(VERSION_CFLAGS) $< \
		$(filter-out host/main.c host/cmd/cmd_start.c,$(HOST_C_SRCS)) \
		host/cmd/cmd_start.c $(HOST_M_SRCS) $(LDFLAGS) -o $@

# These sources are compiled into this test a second time, with readiness,
# image-check, cloud-init and writer limits of seconds and no SSH client
# margin, so their waits end quickly; cmd_start.c with its test seam.
GUEST_WAIT_DEADLINES_SRCS := host/core/guest_deployment.c \
	host/core/remote_mutation.c host/core/provision.c host/cmd/cmd_start.c
$(GUEST_WAIT_DEADLINES_TEST): tests/host/test_guest_wait_deadlines.c \
		$(GUEST_WAIT_DEADLINES_SRCS) $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) -DHAMN_TEST \
		-DGUEST_DEPLOYMENT_READY_TIMEOUT_SEC=2 \
		-DGUEST_IMAGE_VERIFY_TIMEOUT_SEC=1 -DGUEST_CLOUD_INIT_TIMEOUT_SEC=1 \
		-DREMOTE_MUTATION_SLACK_SEC=0 -DSSH_REMOTE_MARGIN_SEC=0 \
		tests/host/test_guest_wait_deadlines.c $(GUEST_WAIT_DEADLINES_SRCS) \
		$(filter-out $(patsubst %.c,$(BUILD)/%.o,$(GUEST_WAIT_DEADLINES_SRCS)),$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

test-portable: hamn-dev
	$(HAMN_DEV) test repository
	bash guest/tests/test_configure_containerd.sh
	bash guest/tests/test_configure_docker.sh
	bash guest/tests/test_make_install_targets.sh
	bash guest/tests/test_guest_deployment_transaction.sh
	bash guest/tests/test_verify_image_contract.sh
	bash guest/tests/test_guest_image_builder.sh

$(PROFILE_READ_TEST): tests/host/test_profile_read.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) $(LDFLAGS) -o $@

$(WORKSPACE_TEST): tests/host/test_workspace.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) $(LDFLAGS) -o $@

# cmd_vmrun.c is compiled for this test a second time, checking its workspace
# every 50 ms, with the VM, the detached spawn and workspace_presence renamed
# to functions of the test.
VMRUN_WORKSPACE_FAKES := vz_vm_create vz_vm_start vz_vm_state \
	vz_vm_request_stop vz_vm_force_stop vz_runloop proc_spawn_daemon \
	workspace_presence
$(VMRUN_WORKSPACE_TEST): tests/host/test_vmrun_workspace.c host/cmd/cmd_vmrun.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) -DWORKSPACE_CHECK_MS=50 \
		$(foreach name,$(VMRUN_WORKSPACE_FAKES),-D$(name)=fake_$(name)) \
		-c host/cmd/cmd_vmrun.c -o $@.vmrun.o
	clang $(filter-out -MMD -MP,$(CFLAGS)) tests/host/test_vmrun_workspace.c \
		$@.vmrun.o $(filter-out $(BUILD)/host/cmd/cmd_vmrun.o,$(HOST_TEST_OBJS)) \
		$(LDFLAGS) -o $@

$(PROFILE_APPLY_TEST): tests/host/test_profile_apply.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) $(LDFLAGS) -o $@

# apply.c is compiled into this test a second time, with the two profile calls
# around its write renamed to functions of the test that fail on request.
$(PROFILE_APPLY_FAULTS_TEST): tests/host/test_profile_apply_faults.c host/core/apply.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) -Dprofile_save=fault_profile_save \
		-Dprofile_read_existing_reason=fault_profile_read_existing_reason \
		tests/host/test_profile_apply_faults.c host/core/apply.c \
		$(filter-out $(BUILD)/host/core/apply.o,$(HOST_TEST_OBJS)) $(LDFLAGS) -o $@

# purge.c is compiled into this test a second time, with its HAMN_TEST
# interruption after the rename. cmd_delete.c is compiled with vm_stop renamed
# to a function of the test, which can leave a VM process behind a stop that
# reported success.
$(PROFILE_PURGE_TEST): tests/host/test_profile_purge.c host/core/purge.c host/cmd/cmd_delete.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) -DHAMN_TEST -Dvm_stop=fault_vm_stop \
		tests/host/test_profile_purge.c host/core/purge.c host/cmd/cmd_delete.c \
		$(filter-out $(BUILD)/host/core/purge.o $(BUILD)/host/cmd/cmd_delete.o,$(HOST_TEST_OBJS)) $(LDFLAGS) -o $@

# admission.c is compiled into this test a second time, with its OS
# measurements renamed to functions of the test that report a chosen host.
ADMISSION_FAKES := sysctlbyname getloadavg IOPSCopyPowerSourcesInfo \
	IOPSGetProvidingPowerSourceType IOPSCopyPowerSourcesList \
	IOPSGetPowerSourceDescription
$(ADMISSION_TEST): tests/host/test_admission.c host/core/admission.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) \
		$(foreach name,$(ADMISSION_FAKES),-D$(name)=fake_$(name)) \
		tests/host/test_admission.c host/core/admission.c \
		$(filter-out $(BUILD)/host/core/admission.o,$(HOST_TEST_OBJS)) $(LDFLAGS) -o $@

# libyaml's allocator is compiled into this test a second time, with malloc
# and realloc renamed to functions of the test that fail on request.
$(PROFILE_YAML_FAULTS_TEST): tests/host/test_profile_yaml_faults.c vendor/libyaml/src/api.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) -Dmalloc=fault_malloc \
		-Drealloc=fault_realloc \
		tests/host/test_profile_yaml_faults.c vendor/libyaml/src/api.c \
		$(filter-out $(BUILD)/vendor/libyaml/src/api.o,$(HOST_TEST_OBJS)) $(LDFLAGS) -o $@

$(BUILD)/tests/test_docker_readiness: tests/host/test_docker_readiness.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) $(LDFLAGS) -o $@

$(BUILD)/tests/test_proc_deadline: tests/host/test_proc_deadline.c host/util/proc.c host/util/proc.h
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< host/util/proc.c -o $@

$(BUILD)/tests/test_ssh_deadline: tests/host/test_ssh_deadline.c $(HOST_TEST_OBJS)
	@mkdir -p $(dir $@)
	clang $(filter-out -MMD -MP,$(CFLAGS)) $< $(HOST_TEST_OBJS) $(LDFLAGS) -o $@

# These share one debug test build: the native-flag-inventory and tui suites run
# `cargo test` binaries themselves, so they stay with `cargo test --locked`.
test-control-rust: host
	$(HAMN_DEV) test native-flag-inventory
	cargo test --locked
	@test "$$(cargo tree --locked --prefix none --format '{p}' | sed -n '/^crossterm v/p' | cut -d ' ' -f 1,2 | sort -u | wc -l | tr -d ' ')" = 1
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui

test-control-native: host $(PROFILE_READ_TEST) $(SERVICE_VIEW_TESTS) $(BUILD)/tests/test_docker_readiness $(BUILD)/tests/test_proc_deadline $(BUILD)/tests/test_ssh_deadline
	$(HAMN_DEV) test control-signed-bootstrap
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-create-plugins
	clang $(filter-out -MMD -MP,$(CFLAGS)) tests/host/test_operation.c host/core/operation.c host/core/log.c host/util/fs.c vendor/cjson/cJSON.c -o $(BUILD)/tests/test_operation
	$(BUILD)/tests/test_operation
	clang $(filter-out -MMD -MP,$(CFLAGS)) tests/host/test_operation_preflight.c host/core/operation.c host/core/log.c host/util/fs.c vendor/cjson/cJSON.c -o $(BUILD)/tests/test_operation_preflight
	$(BUILD)/tests/test_operation_preflight
	clang $(filter-out -MMD -MP,$(CFLAGS)) tests/host/test_log.c host/core/log.c vendor/cjson/cJSON.c -o $(BUILD)/tests/test_log
	$(BUILD)/tests/test_log
	clang $(filter-out -MMD -MP,$(CFLAGS)) tests/host/test_remote_mutation.c host/core/remote_mutation.c -o $(BUILD)/tests/test_remote_mutation
	$(BUILD)/tests/test_remote_mutation
	clang $(filter-out -MMD -MP,$(CFLAGS)) tests/host/test_proc_early_exit.c -o $(BUILD)/tests/test_proc_early_exit
	$(BUILD)/tests/test_proc_early_exit
	clang $(filter-out -MMD -MP,$(CFLAGS)) tests/host/test_proc_cancel_race.c -o $(BUILD)/tests/test_proc_cancel_race
	$(BUILD)/tests/test_proc_cancel_race
	$(HAMN_DEV) test remote-cancel-boundaries
	HAMN=$(HOST_BIN) $(HAMN_DEV) test start-preflight
	clang $(filter-out -MMD -MP,$(CFLAGS)) tests/host/test_proc_cancellation.c host/util/proc.c -o $(BUILD)/tests/test_proc_cancellation
	$(BUILD)/tests/test_proc_cancellation
	$(BUILD)/tests/test_proc_deadline
	SSH_DEADLINE_TEST=$(BUILD)/tests/test_ssh_deadline $(HAMN_DEV) test ssh-deadline
	$(HAMN_DEV) test docker-readiness
	$(PROFILE_READ_TEST)
	set -e; for test in $(SERVICE_VIEW_TESTS); do $$test; done
	HAMN=$(HOST_BIN) $(HAMN_DEV) test service-build
	HAMN=$(HOST_BIN) $(HAMN_DEV) test service-views
	HAMN=$(HOST_BIN) $(HAMN_DEV) test core-worker
	HAMN=$(HOST_BIN) $(HAMN_DEV) test docker-api
	HAMN=$(HOST_BIN) $(HAMN_DEV) test docker-context
	HAMN=$(HOST_BIN) $(HAMN_DEV) test kubernetes-api
	HAMN=$(HOST_BIN) $(HAMN_DEV) test exec-auth

# The TUI, workspace and packaging regressions of test-control, after test-control-native.
test-control-tui: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-navigation
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-review-improvements
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-services
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-session-management
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-workspaces
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-outcomes
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-native-regressions
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-command-completion
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-quoting
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-reload
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-refresh
	HAMN=$(HOST_BIN) $(HAMN_DEV) test native-query-lifetime
	HAMN=$(HOST_BIN) $(HAMN_DEV) test workspace-live-checks
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-docker-all
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-docker-images
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-docker-config
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-kubectl-output
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-cluster-target
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-picker-restore
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-environment-actions
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-tls-target
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-backpressure
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-guarded-delete
	HAMN=$(HOST_BIN) $(HAMN_DEV) test tui-ssh-timeout
	cargo test --locked -p hamn-dev
	$(HAMN_DEV) test rust-sdk
	HAMN=$(HOST_BIN) $(HAMN_DEV) test single-binary

test-workflows:
	@command -v actionlint >/dev/null || { \
		echo "actionlint is required for test-workflows" >&2; exit 1; \
	}
	actionlint -config-file .github/actionlint.yaml .github/workflows/*.yml

# Every local macOS gate, in order. test-local-macos runs them serially in one
# checkout (the release workflow does this before publishing). Gates listed
# with <gate>_PARTS are run as those parts, in order.
LOCAL_MACOS_GATES := test-workflows test-portable test-core-quality test-control \
	test-port-forwarding host test-profile-state test-guest-deployment \
	test-diagnostics test-install test-uninstall test-update test-kubernetes-cli \
	test-release-artifacts test-release-gate test-hosted-validation \
	test-release-publish test-release-version test-release-request \
	test-public-export test-release-repository-preflight
test-control_PARTS := test-control-native test-control-tui test-control-rust
test-install_PARTS := test-install-script test-install-cleanup \
	test-install-system-tools test-install-bootstrap
test-update_PARTS := test-update-properties test-update-native \
	test-update-concurrency test-update-recovery \
	test-update-check test-update-cli test-update-ux-redirected test-update-ux-pty \
	test-update-script
LOCAL_MACOS_LEAVES := $(foreach gate,$(LOCAL_MACOS_GATES),$(or $($(gate)_PARTS),$(gate)))

# PR CI runs the same leaves on independent macOS machines (GitHub runs at
# most five macOS jobs at once), each shard in its own checkout. Every
# installer/updater gate owns its HOME and install roots, so gates of one
# user may overlap. Each shard runs, after building build/hamn once:
# - CI_MACOS_SHARD_<n>: the main lane, serially, except its
#   CI_MACOS_SIDE_GATES, which run beside it;
# - CI_MACOS_SHARD_<n>_UPDATER: a second lane of CI_MACOS_UPDATER_GATES,
#   also beside the main lane.
#   Side and updater-lane gates never rebuild build/hamn and only read it;
# - CI_MACOS_ALONE_GATES last, with nothing beside them: they rebuild
#   build/hamn as other versions, or (test-control-rust) hold cancellation
#   deadline tests that timed out beside other lanes (run 36140673204).
# Balance by measured durations; check-ci-macos-shards proves the shards
# partition the leaves and every lane holds only gates of its class.
CI_MACOS_SHARDS := 1 2 3 4 5
# Timing-sensitive PTY gates (test-control-native, test-control-tui) run
# beside at most one heavy updater lane. test-control-rust stays on shard 4,
# whose Cargo cache carries target/debug.
CI_MACOS_SHARD_1 := test-update-recovery test-port-forwarding \
	test-kubernetes-cli test-diagnostics test-release-gate test-workflows \
	test-guest-deployment test-hosted-validation
CI_MACOS_SHARD_1_UPDATER := test-update-cli
CI_MACOS_SHARD_2 := test-update-ux-redirected test-update-native test-uninstall \
	test-update-check
CI_MACOS_SHARD_2_UPDATER := test-update-ux-pty test-install-bootstrap
CI_MACOS_SHARD_3 := test-install-cleanup test-install-script \
	test-control-native test-profile-state test-release-artifacts
CI_MACOS_SHARD_3_UPDATER :=
CI_MACOS_SHARD_4 := test-core-quality test-portable test-public-export \
	test-release-version test-release-request test-release-repository-preflight \
	test-control-tui test-control-rust
CI_MACOS_SHARD_4_UPDATER := test-install-system-tools test-update-concurrency \
	test-update-properties
CI_MACOS_SHARD_5 := host test-update-script test-release-publish
CI_MACOS_SHARD_5_UPDATER :=
CI_MACOS_LEAVES := $(foreach shard,$(CI_MACOS_SHARDS),$(CI_MACOS_SHARD_$(shard)) $(CI_MACOS_SHARD_$(shard)_UPDATER))
CI_MACOS_SIDE_GATES := test-control-native test-control-tui \
	test-profile-state test-guest-deployment test-port-forwarding \
	test-kubernetes-cli test-diagnostics test-release-gate test-workflows
CI_MACOS_UPDATER_GATES := test-install-script test-install-cleanup \
	test-install-system-tools test-install-bootstrap test-uninstall \
	test-update-properties test-update-native test-update-concurrency \
	test-update-recovery test-update-cli \
	test-update-ux-redirected test-update-ux-pty
CI_MACOS_ALONE_GATES := test-update-script test-release-artifacts \
	test-release-publish test-hosted-validation test-control-rust
ci_macos_side = $(filter $(CI_MACOS_SIDE_GATES),$(CI_MACOS_SHARD_$(1)))
ci_macos_alone = $(filter $(CI_MACOS_ALONE_GATES),$(CI_MACOS_SHARD_$(1)))
ci_macos_main = $(filter-out $(CI_MACOS_SIDE_GATES) $(CI_MACOS_ALONE_GATES),$(CI_MACOS_SHARD_$(1)))
ci_macos_updater = $(CI_MACOS_SHARD_$(1)_UPDATER)
ci_macos_parallel = $(or $(call ci_macos_side,$(1)),$(call ci_macos_updater,$(1)))
# One recipe line per gate, so a failure stops its lane and, with GNU Make
# 4's --output-sync=line, each gate's output appears when it finishes.
# Every gate uses the hamn-dev that `make host` built before the lanes
# (-o hamn-dev). Even with nothing to rebuild, Cargo on macOS replaces
# $(HAMN_DEV) with a new copy, so a lane that ran it while another lane's
# Cargo did so failed with "No such file or directory" (run 36248017013).
define ci-macos-gate
$(MAKE) -o hamn-dev $(1)

endef
# Lanes beside the main lane also use the build/hamn already built (-o host).
define ci-macos-beside-gate
$(MAKE) -o hamn-dev -o host $(1)

endef
CI_MACOS_OUTPUT_SYNC := $(if $(filter output-sync,$(.FEATURES)),--output-sync=line)

test-local-macos:
	$(foreach gate,$(LOCAL_MACOS_GATES),$(MAKE) $(gate) &&) :

test-control test-install test-update:
	$(foreach part,$($@_PARTS),$(MAKE) $(part) &&) :

# Build build/hamn once, run the lanes together, then the alone gates. A
# shard without concurrent lanes stays outside a jobserver, so Cargo and the
# C core keep every CPU.
ci-macos-shard-%: check-ci-macos-shards
	@test -n "$(CI_MACOS_SHARD_$*)" || { echo "FAIL: unknown CI macOS shard: $*" >&2; exit 2; }
	$(MAKE) host
	$(MAKE) $(if $(call ci_macos_parallel,$*),-j3 $(CI_MACOS_OUTPUT_SYNC)) ci-macos-main-$* ci-macos-side-$* ci-macos-updater-$*
	$(foreach gate,$(call ci_macos_alone,$*),$(call ci-macos-gate,$(gate)))

ci-macos-main-%:
	$(foreach gate,$(call ci_macos_main,$*),$(call ci-macos-gate,$(gate)))

ci-macos-side-%:
	$(foreach gate,$(call ci_macos_side,$*),$(call ci-macos-gate,$(gate)))

ci-macos-updater-%:
	$(foreach gate,$(call ci_macos_updater,$*),$(call ci-macos-beside-gate,$(gate)))

check-ci-macos-shards:
	@test "$(sort $(CI_MACOS_LEAVES))" = "$(sort $(LOCAL_MACOS_LEAVES))" && \
		test "$(words $(CI_MACOS_LEAVES))" = "$(words $(LOCAL_MACOS_LEAVES))" || { \
		echo "FAIL: CI macOS shards must run every local macOS gate exactly once" >&2; exit 1; }
	@test -z "$(filter-out $(LOCAL_MACOS_LEAVES),$(CI_MACOS_SIDE_GATES) $(CI_MACOS_UPDATER_GATES) $(CI_MACOS_ALONE_GATES))" || { \
		echo "FAIL: CI macOS lane classes name unknown gates" >&2; exit 1; }
	@test -z "$(filter-out $(CI_MACOS_UPDATER_GATES),$(foreach shard,$(CI_MACOS_SHARDS),$(call ci_macos_updater,$(shard))))" || { \
		echo "FAIL: an updater lane holds a gate outside CI_MACOS_UPDATER_GATES" >&2; exit 1; }
	@test -z "$(filter $(CI_MACOS_ALONE_GATES),$(CI_MACOS_SIDE_GATES) $(CI_MACOS_UPDATER_GATES))" || { \
		echo "FAIL: a gate that rebuilds build/hamn is listed beside the main lane" >&2; exit 1; }

print-ci-macos-shards:
	@echo $(CI_MACOS_SHARDS)

test-port-forwarding: hamn-dev
	$(HAMN_DEV) test port-forwarding

test-qcow2: host
	@test -n "$(HAMN_QCOW2_IMAGE)" || { \
		echo "HAMN_QCOW2_IMAGE must name a signed guest image fixture" >&2; exit 2; \
	}
	HAMN=$(HOST_BIN) $(HAMN_DEV) test qcow2 $(HAMN_QCOW2_IMAGE)

test-profile-state: host $(LIFECYCLE_LOCK_TEST) $(CTLSOCK_TEST) $(CONSOLE_TEST) $(VM_OWNER_TEST) \
		$(CAPPED_LOG_TEST) $(SERVICE_LIFECYCLE_TEST) \
		$(SERVICE_LAUNCHD_TEST) $(FS_TEST) \
		$(SERVICE_MACHINE_TEST) $(SERVICE_RELAY_TEST) $(SERVICE_BOOTKIT_TEST) \
		$(SERVICE_BOOTKIT_TEST)-embedded \
		$(SERVICE_MESH_TEST) $(SERVICE_RUN_TEST) \
		$(SERVICE_IMAGE_TEST) \
		$(SERVICE_DEFINITION_TEST) $(SERVICE_RECORD_TEST) $(SERVICE_APPLY_TEST) \
		$(SERVICE_POLICY_TEST) $(SERVICE_PATTERNS_TEST) \
		$(SERVICE_DEFINITION_FAULTS_TEST) \
		$(SERVICE_CONTROL_TEST) $(SERVICE_REPLACE_TEST) \
		$(SEED_MOUNTS_TEST) $(PROVISION_TEST) $(DEPLOYMENT_FINGERPRINT_TEST) \
		$(MANAGED_GUEST_IMAGE_TEST) $(SSH_OPTIONS_TEST) \
		$(GUEST_FILESYSTEM_TEST) $(GUEST_PANIC_TEST) $(VZ_DISK_CONFIG_TEST) \
		$(START_DOCKER_CONTEXT_RETRY_TEST) $(RAW_CACHE_TEST) $(VMRUN_IDENTITY_TEST) \
		$(PROFILE_APPLY_TEST) $(PROFILE_APPLY_FAULTS_TEST) \
		$(PROFILE_PURGE_TEST) $(ADMISSION_TEST) $(WORKSPACE_TEST) $(VMRUN_WORKSPACE_TEST) \
		$(PROFILE_YAML_FAULTS_TEST) $(GUEST_WAIT_DEADLINES_TEST) \
		$(SERVICE_FOLDERS_TEST)
	rm -rf $(BUILD)/tests/raw-cache-data && mkdir -p $(BUILD)/tests/raw-cache-data
	$(RAW_CACHE_TEST) $(BUILD)/tests/raw-cache-data
	rm -rf $(BUILD)/tests/raw-cache-data
	$(CTLSOCK_TEST)
	$(CONSOLE_TEST)
	$(VM_OWNER_TEST)
	$(CAPPED_LOG_TEST)
	$(SERVICE_LIFECYCLE_TEST)
	$(SERVICE_LAUNCHD_TEST)
	$(SERVICE_MACHINE_TEST)
	$(SERVICE_RELAY_TEST)
	$(SERVICE_MESH_TEST)
	$(SERVICE_RUN_TEST)
	$(SERVICE_BOOTKIT_TEST)
	$(SERVICE_BOOTKIT_TEST)-embedded --embedded
	$(SERVICE_IMAGE_TEST)
	$(SERVICE_DEFINITION_TEST)
	$(SERVICE_RECORD_TEST)
	$(SERVICE_POLICY_TEST)
	$(SERVICE_PATTERNS_TEST)
	$(SERVICE_DEFINITION_FAULTS_TEST)
	$(SERVICE_APPLY_TEST)
	$(SERVICE_CONTROL_TEST)
	$(SERVICE_REPLACE_TEST)
	$(FS_TEST)
	$(SEED_MOUNTS_TEST)
	$(PROVISION_TEST)
	$(DEPLOYMENT_FINGERPRINT_TEST)
	$(MANAGED_GUEST_IMAGE_TEST)
	$(SSH_OPTIONS_TEST)
	$(GUEST_FILESYSTEM_TEST)
	$(GUEST_PANIC_TEST)
	$(VZ_DISK_CONFIG_TEST)
	$(START_DOCKER_CONTEXT_RETRY_TEST)
	$(GUEST_WAIT_DEADLINES_TEST)
	$(LIFECYCLE_LOCK_TEST)
	$(SERVICE_FOLDERS_TEST)
	$(VMRUN_IDENTITY_TEST)
	$(PROFILE_APPLY_TEST)
	$(PROFILE_APPLY_FAULTS_TEST)
	$(PROFILE_PURGE_TEST)
	$(ADMISSION_TEST)
	$(WORKSPACE_TEST)
	$(VMRUN_WORKSPACE_TEST)
	$(PROFILE_YAML_FAULTS_TEST)
	HAMN=$(HOST_BIN) $(HAMN_DEV) test profile-yaml
	HAMN=$(HOST_BIN) $(HAMN_DEV) test vm-apply
	HAMN=$(HOST_BIN) $(HAMN_DEV) test vm-reset
	HAMN=$(HOST_BIN) $(HAMN_DEV) test vm-purge
	HAMN=$(HOST_BIN) $(HAMN_DEV) test vm-up
	bash guest/tests/test_guest_deployment_transaction.sh

test-guest-deployment: host $(DEPLOYMENT_RECOVERY_TEST)
	$(MAKE) -C guest test-cri-status
	$(MAKE) -C guest test-mount-inotify
	bash guest/tests/test_guest_deployment_transaction.sh
	$(DEPLOYMENT_RECOVERY_TEST)
	bash guest/tests/test_make_install_targets.sh
	bash guest/tests/test_configure_docker.sh
	bash guest/tests/test_verify_image_contract.sh
	bash guest/tests/test_guest_image_builder.sh
	$(MAKE) -C guest test-strict-json test-image-tools test-init test-helper

test-diagnostics: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test diagnostics

test-install-script: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test host-install
	HAMN=$(HOST_BIN) $(HAMN_DEV) test released-migration

test-install-cleanup: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test generation-cleanup

test-install-system-tools: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test install-system-tools

test-install-bootstrap: host
	$(HAMN_DEV) test bootstrap-acquire

test-uninstall: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test uninstall

test-update-properties: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test upgrade-properties

test-update-native: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test upgrade-native

test-update-concurrency: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test upgrade-concurrency

test-update-recovery: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test upgrade-recovery-ownership

test-update-check: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test update-check

test-update-cli: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test upgrade-cli

test-update-ux-redirected: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test update-ux redirected

test-update-ux-pty: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test update-ux pty

test-update-script: host
	$(HAMN_DEV) test update-transaction

# Candidate tests build their own release versions and never read the
# checkout's build/hamn, so they do not rebuild it first. The release
# drivers are hamn-dev subcommands run in this checkout; shell tests that
# still call them get hamn-dev as HAMN_DEV (an absolute path).
RELEASE_TOOL := HAMN_DEV=$(abspath $(HAMN_DEV))

test-release-artifacts: hamn-dev
	$(HAMN_DEV) test release-artifacts

# hosted-validation builds a real candidate (replacing build/hamn, then
# restoring it); release-candidate checks the builder's inputs.
test-hosted-validation: hamn-dev
	$(HAMN_DEV) test hosted-validation
	$(HAMN_DEV) test release-candidate

test-release-gate: hamn-dev
	$(HAMN_DEV) test release-physical
	$(HAMN_DEV) test release-gate

# release-publish promotes a real candidate (built as in test-hosted-validation)
# and synthetic ones; it builds guest/build/hamn-image-tool.
test-release-publish: hamn-dev
	$(HAMN_DEV) test release-publish

test-release-version: hamn-dev
	$(HAMN_DEV) test release-version
	$(HAMN_DEV) test release-github
	$(HAMN_DEV) test release-network

test-release-request: hamn-dev
	$(HAMN_DEV) test release-request

test-public-export: hamn-dev
	$(HAMN_DEV) test public-export

test-release-repository-preflight: hamn-dev
	$(HAMN_DEV) test release-repository-preflight

release-candidate: hamn-dev
	$(HAMN_DEV) release build-candidate

release-hosted-validation: hamn-dev
	$(HAMN_DEV) release hosted-validation

# Records, in the candidate job, that the candidate's own client accepts the
# update manifest publication will generate (see release/publish.rs).
release-validate-manifest: hamn-dev
	$(HAMN_DEV) release validate-manifest "$(STABLE_TAG)" "$(RELEASE_REF)" "$(CANDIDATE_DIR)" "$(OUTPUT_FILE)"

# The physical harness is hamn-dev built here from the checkout that the
# gate then requires to be clean and to match the candidate's source.
release-gate: hamn-dev
	$(HAMN_DEV) release gate

test-kubernetes-cli: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test kubernetes-api
	bash guest/tests/test_configure_containerd.sh

test-core-quality: host
	HAMN=$(HOST_BIN) $(HAMN_DEV) test core-quality

clean:
	rm -rf $(BUILD)

# Opt-in physical Apple Silicon gate. Deliberately excluded from hosted CI
# and test-local-macos: those successes do not establish real VM success.
test-workspace-live:
	@test "$$(uname -s)/$$(uname -m)" = Darwin/arm64 || { \
		echo "test-workspace-live requires an Apple Silicon macOS host" >&2; exit 2; \
	}
	$(MAKE) -j1 host
	$(HAMN_DEV) test workspace-live --binary $(HOST_BIN) --cache "$(WORKSPACE_LIVE_CACHE)"
