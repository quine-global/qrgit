VERSION = v$(shell cargo pkgid | cut -d'#' -f2)
CONTAINER = forge.in.quineglobal.com/quine-global/rgit
ENGINE = podman

default:
	${ENGINE} build --no-cache --tag ${CONTAINER}:${VERSION} .
enter:
	${ENGINE} run -it --entrypoint /bin/sh ${CONTAINER}:${VERSION} -l
push:
	${ENGINE} push ${CONTAINER}:${VERSION}
