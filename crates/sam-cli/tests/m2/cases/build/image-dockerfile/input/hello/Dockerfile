FROM public.ecr.aws/lambda/python:3.13-x86_64
ARG GREETING
ENV GREETING=${GREETING}
COPY app.py ./
CMD ["app.handler"]
