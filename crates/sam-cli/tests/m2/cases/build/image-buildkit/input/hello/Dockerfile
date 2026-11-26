FROM scratch AS final
ARG GREETING
ENV GREETING=${GREETING}
COPY app.py /var/task/
CMD ["app.handler"]
