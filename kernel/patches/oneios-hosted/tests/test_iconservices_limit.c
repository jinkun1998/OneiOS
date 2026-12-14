/*
 * Host test of hosted 0135: only iconservicesagent receives the opt-in jetsam limit floor.
 */
#include <stdint.h>
#include <stdio.h>
#include <string.h>

static int failures;

#define CHECK(condition) do { if (!(condition)) { fprintf(stderr, "FAIL: %s\n", #condition); failures++; } } while (0)

int main(void)
{
	CHECK(oneios_iconservices_limit_floor("iconservicesagent", 256, 93) == 256);
	CHECK(oneios_iconservices_limit_floor("iconservicesagen", 256, 93) == 256);
	CHECK(oneios_iconservices_limit_floor("iconservicesagent", 256, 512) == 512);
	CHECK(oneios_iconservices_limit_floor("SpringBoard", 256, 93) == 93);
	CHECK(oneios_iconservices_limit_floor("iconservicesagent", 0, 93) == 93);
	CHECK(oneios_iconservices_limit_floor(NULL, 256, 93) == 93);
	if (failures == 0) {
		printf("0135: iconservicesagent jetsam limit floor: 6 cases\n");
	}
	return failures != 0;
}
