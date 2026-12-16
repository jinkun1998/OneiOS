#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <string.h>

int main(void)
{
    assert(hosted_named_background_wants("", "WidgetRenderer_Default") == false);
    assert(hosted_named_background_wants("WidgetRenderer_Default", "WidgetRenderer_Default") == true);
    assert(hosted_named_background_wants("WidgetRenderer_Default", "WidgetRenderer_Default2") == false);
    assert(hosted_named_background_wants("Spotlight,WidgetRenderer_Default", "WidgetRenderer_Default") == true);
    assert(hosted_named_background_wants("Spotlight,WidgetRenderer_Default", "MercuryPosterExtension") == false);
    return 0;
}
