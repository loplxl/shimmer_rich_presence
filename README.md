# a component of shimmer software


this can be run separately from shimmer software and it should work as intended


there are two sections here, the main one, and "claudeified"


given that this program is likely to not be updated again, we thought it would be a good idea to try and reduce the memory footprint as much as possible, we did this by throwing it into claude and removing dependencies, so that it works in native rust, decreasing file size, memory usage and cpu cycles wasted.


this allows us to make assumptions in the context of shimmer and save as much resources as possible


the main part of the software is fully human written and was used in shimmer software 1.7.1.1, but to make this software as not intrusive as possible, this was the best course of action
